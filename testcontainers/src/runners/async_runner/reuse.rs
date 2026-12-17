use std::{collections::BTreeMap, sync::Arc};

use bollard::{
    models::{ContainerCreateBody, ContainerInspectResponse, ContainerStateStatusEnum},
    query_parameters::{CreateContainerOptions, CreateContainerOptionsBuilder},
};
use tokio::sync::OwnedMutexGuard;

use super::{startup::StartupDeadline, DEFAULT_STARTUP_TIMEOUT};
#[cfg(feature = "host-port-exposure")]
use crate::core::containers::host::HostPortExposure;
use crate::{
    core::{
        cleanup::{CleanupPolicy, ContainerResource},
        client::{Client, ClientError},
        containers::async_container::raw::RawContainer,
        copy::CopySnapshot,
        error::{ContainerMissingInfo, Result, TestcontainersError},
        reuse::{session_id, ReusableResources, ReuseCoordinator, ReuseIdentity},
        ContainerState, ReuseError,
    },
    ContainerAsync, ContainerRequest, Image, ReuseDirective,
};

/// Holds captured inputs and serializes this request until startup or rollback finishes.
pub(super) struct ReuseRequest {
    name: String,
    identity: ReuseIdentity,
    session: Option<String>,
    copies: Vec<CopySnapshot>,
    coordinator: ReuseCoordinator,
    deadline: StartupDeadline,
    primary_network: Option<String>,
    _lock: OwnedMutexGuard<()>,
}

impl ReuseRequest {
    pub(super) async fn prepare<I: Image>(
        client: &Client,
        request: &ContainerRequest<I>,
        config: &mut ContainerCreateBody,
        options: &mut Option<CreateContainerOptions>,
    ) -> Result<Option<Self>> {
        let session = match request.reuse() {
            ReuseDirective::Never => return Ok(None),
            ReuseDirective::CurrentSession => Some(session_id().to_string()),
            ReuseDirective::Always => None,
        };
        // Hash and upload the same captured payload, even if a source changes later.
        let mut copies = Vec::new();
        // Image implementations need not return a Send iterator. Keep only its
        // references across await points, without copying the source payloads.
        for source in request.copy_to_sources().collect::<Vec<_>>() {
            copies.push(
                CopySnapshot::capture(source)
                    .await
                    .map_err(ClientError::CopyToContainerError)?,
            );
        }
        if let Some(env) = config.env.as_mut() {
            let values: BTreeMap<_, _> = env
                .iter()
                .filter_map(|entry| entry.split_once('='))
                .collect();
            *env = values
                .into_iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
        }
        let digests: Vec<_> = copies.iter().map(|copy| copy.digest().to_owned()).collect();
        let identity = ReuseIdentity::new(config, options.as_ref(), request.networks(), &digests)?;
        let name = identity.container_name(request.container_name().as_deref(), session.as_deref());
        let coordinator = ReuseCoordinator::new(client.endpoint());
        let timeout = request.startup_timeout().unwrap_or(DEFAULT_STARTUP_TIMEOUT);
        let deadline = StartupDeadline::new(timeout);
        let lock = deadline.run(coordinator.lock(&name)).await??;
        identity.apply_labels(
            config.labels.get_or_insert_with(Default::default),
            session.as_deref(),
        );
        options
            .get_or_insert_with(|| CreateContainerOptionsBuilder::new().build())
            .name = Some(name.clone());
        Ok(Some(Self {
            name,
            identity,
            session,
            copies,
            coordinator,
            deadline,
            primary_network: config
                .host_config
                .as_ref()
                .and_then(|host| host.network_mode.clone()),
            _lock: lock,
        }))
    }

    pub(super) async fn find(&self, client: &Client) -> Result<Option<ExistingContainer<'_>>> {
        self.deadline
            .run(ReusableResources::reconcile(client, &self.name))
            .await??;
        let inspected = self
            .deadline
            .run(client.inspect_optional(&self.name))
            .await??;
        let Some(existing) = inspected else {
            return Ok(None);
        };
        self.identity
            .validate_container(&self.name, self.session.as_deref(), &existing)?;
        // Capture the previous run before restart: the next run may exit before
        // a subsequent inspect, changing FinishedAt again.
        let readiness_since = existing
            .state
            .as_ref()
            .and_then(|state| state.finished_at.clone());
        let id = existing
            .id
            .clone()
            .ok_or_else(|| ContainerMissingInfo::new(&self.name, "Id"))?;
        self.coordinator.ensure_initialized(&id)?;
        let state = ExistingState::from_inspect(&id, &existing)?;
        Ok(Some(ExistingContainer {
            id,
            name: &self.name,
            state,
            coordinator: &self.coordinator,
            deadline: self.deadline,
            readiness_since,
            primary_network: self.primary_network.as_deref(),
        }))
    }

    pub(super) fn retain(&self, resource: Arc<ContainerResource>) {
        ReusableResources::retain(&self.name, resource);
    }

    pub(super) fn deadline(&self) -> StartupDeadline {
        self.deadline
    }

    pub(super) fn coordinator(&self) -> &ReuseCoordinator {
        &self.coordinator
    }

    pub(super) async fn upload_copies(&mut self, client: &Client, id: &str) -> Result<()> {
        for copy in self.copies.drain(..) {
            client.upload_archive(id, copy.into_reader()).await?;
        }
        Ok(())
    }
}

/// A verified existing resource. It borrows the request so its startup lock stays held.
pub(super) struct ExistingContainer<'a> {
    id: String,
    name: &'a str,
    state: ExistingState,
    coordinator: &'a ReuseCoordinator,
    deadline: StartupDeadline,
    readiness_since: Option<String>,
    primary_network: Option<&'a str>,
}

enum ExistingState {
    Running,
    Stopped,
}

impl ExistingState {
    fn from_inspect(id: &str, inspected: &ContainerInspectResponse) -> Result<Self> {
        let status = inspected
            .state
            .as_ref()
            .and_then(|state| state.status.as_ref());
        match status {
            Some(ContainerStateStatusEnum::RUNNING) => Ok(Self::Running),
            Some(ContainerStateStatusEnum::EXITED) => Ok(Self::Stopped),
            _ => Err(ReuseError::InvalidState {
                id: id.to_owned(),
                state: status
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "unknown".to_owned()),
            }
            .into()),
        }
    }
}

impl ExistingContainer<'_> {
    pub(super) async fn acquire<I: Image>(
        self,
        client: Arc<Client>,
        request: ContainerRequest<I>,
        #[cfg(feature = "host-port-exposure")] host_port_exposure: Option<HostPortExposure>,
    ) -> Result<ContainerAsync<I>> {
        // A borrower does not own rollback: failure must preserve existing resources.
        self.deadline
            .run(async {
                request
                    .networks
                    .verify_reuse(&client, &self.id, self.primary_network)
                    .await?;
                let policy = CleanupPolicy::for_request(client.config.command(), &request);
                let mut state = self.state;
                let mut readiness_since = self.readiness_since;
                let resource = if let Some(resource) = ReusableResources::get(&client, &self.id) {
                    resource
                } else {
                    let inspected = client
                        .inspect_optional(&self.id)
                        .await?
                        .ok_or_else(|| TestcontainersError::other(ResourceRemoved))?;
                    state = ExistingState::from_inspect(&self.id, &inspected)?;
                    readiness_since = inspected.state.and_then(|state| state.finished_at);
                    let networks = request
                        .networks
                        .managed(&client, self.primary_network)
                        .await?;
                    let resource =
                        ContainerResource::new(self.id.clone(), client.clone(), policy, networks);
                    ReusableResources::retain(self.name, resource.clone());
                    #[cfg(feature = "watchdog")]
                    crate::watchdog::register(resource.clone(), true);
                    resource
                };
                let _acquisition = resource.acquire().await?;
                match state {
                    ExistingState::Stopped => {
                        self.coordinator.begin_initialization(&self.id)?;
                        client.start_container(&self.id).await?;
                    }
                    ExistingState::Running => {}
                }
                // StartedAt can follow the first log. Use the previous FinishedAt,
                // captured before startup, so immediate output remains visible.
                let raw = RawContainer::new(self.id.clone(), client.clone())
                    .with_readiness_since(readiness_since);
                if let ExistingState::Stopped = state {
                    let state = ContainerState::from_raw(&raw).await?;
                    for command in request.image().exec_before_ready(state)? {
                        raw.exec(command).await?;
                    }
                }
                raw.block_until_ready(request.ready_conditions()).await?;
                if let ExistingState::Stopped = state {
                    let state = ContainerState::from_raw(&raw).await?;
                    for command in request.image().exec_after_start_async(state).await? {
                        raw.exec(command).await?;
                    }
                    self.coordinator.clear_initialization(&self.id)?;
                }
                let container = ContainerAsync::construct(
                    resource,
                    request,
                    #[cfg(feature = "host-port-exposure")]
                    host_port_exposure,
                );
                container.finish_startup()?;
                Ok(container)
            })
            .await?
    }
}

#[derive(Debug, thiserror::Error)]
#[error("container was removed while acquiring it for reuse")]
struct ResourceRemoved;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::{
        test_support::{Response, TestDocker},
        GenericImage, ImageExt,
    };

    #[tokio::test]
    async fn adoption_restarts_using_the_newer_inspected_status() {
        let started = Arc::new(AtomicBool::new(false));
        let docker = TestDocker::new({
            let started = started.clone();
            move |request| {
                let started = started.clone();
                async move {
                    if request.path.ends_with("/start") {
                        started.store(true, Ordering::SeqCst);
                        return Response::new(204, "");
                    }
                    assert!(request.path.contains("/containers/adopted/json"));
                    let running = started.load(Ordering::SeqCst);
                    let body = serde_json::json!({
                        "Id":"adopted", "State":{
                            "Running":running,
                            "Status":if running {"running"} else {"exited"},
                            "FinishedAt":"2026-12-16T00:00:00Z"
                        }, "NetworkSettings":{"Ports":{}}
                    });
                    Response::new(200, body.to_string())
                }
            }
        })
        .await;
        let coordinator = ReuseCoordinator::new(docker.client.endpoint());
        let candidate = ExistingContainer {
            id: "adopted".to_owned(),
            name: "adopted",
            state: ExistingState::Running,
            coordinator: &coordinator,
            deadline: StartupDeadline::new(DEFAULT_STARTUP_TIMEOUT),
            readiness_since: None,
            primary_network: None,
        };
        let container = candidate
            .acquire(
                docker.client.clone(),
                GenericImage::new("unused", "tag").with_reuse(ReuseDirective::Always),
                #[cfg(feature = "host-port-exposure")]
                None,
            )
            .await
            .unwrap();
        assert!(
            started.load(Ordering::SeqCst),
            "the newer EXITED observation must trigger restart"
        );
        // This test owns no real Docker resource.
        let resource = ReusableResources::get(&docker.client, container.id()).unwrap();
        ReusableResources::forget(&resource);
        #[cfg(feature = "watchdog")]
        crate::watchdog::unregister(resource.key());
    }
}
