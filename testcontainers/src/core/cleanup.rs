use std::sync::{Arc, Mutex};
#[cfg(feature = "reusable-containers")]
use std::{collections::HashMap, sync::OnceLock};

use bollard::errors::Error as BollardError;

#[cfg(feature = "reusable-containers")]
use super::network::NetworkAttachments;
use super::{
    client::{Client, ClientError},
    env::Command,
    error::{Result, TestcontainersError},
    network::NetworkLease,
};
use crate::{ContainerRequest, Image};

/// Automatic cleanup of a successfully initialized container.
/// Startup rollback is separate: even persistent containers must finish setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupPolicy {
    OnDrop,
    #[cfg(feature = "reusable-containers")]
    OnInterrupt,
    #[cfg(feature = "reusable-containers")]
    Persistent,
    Keep,
}

impl CleanupPolicy {
    pub(crate) fn for_request<I: Image>(command: Command, _request: &ContainerRequest<I>) -> Self {
        match command {
            Command::Keep => Self::Keep,
            Command::Remove => {
                #[cfg(feature = "reusable-containers")]
                {
                    match _request.reuse() {
                        crate::ReuseDirective::Never => Self::OnDrop,
                        crate::ReuseDirective::CurrentSession => Self::OnInterrupt,
                        crate::ReuseDirective::Always => Self::Persistent,
                    }
                }
                #[cfg(not(feature = "reusable-containers"))]
                Self::OnDrop
            }
        }
    }

    pub(crate) fn remove_on_failed_start(self) -> bool {
        match self {
            Self::OnDrop => true,
            #[cfg(feature = "reusable-containers")]
            Self::OnInterrupt | Self::Persistent => true,
            Self::Keep => false,
        }
    }

    pub(crate) fn remove_on_drop(self) -> bool {
        match self {
            Self::OnDrop => true,
            #[cfg(feature = "reusable-containers")]
            Self::OnInterrupt | Self::Persistent => false,
            Self::Keep => false,
        }
    }

    #[cfg(feature = "watchdog")]
    pub(crate) fn remove_on_interrupt(self) -> bool {
        match self {
            Self::OnDrop => true,
            #[cfg(feature = "reusable-containers")]
            Self::OnInterrupt => true,
            #[cfg(feature = "reusable-containers")]
            Self::Persistent => false,
            Self::Keep => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ContainerKey {
    pub(crate) docker_host: String,
    pub(crate) id: String,
}

#[cfg(feature = "reusable-containers")]
#[derive(Debug, thiserror::Error)]
#[error("container was removed while acquiring it for reuse")]
struct ResourceRemoved;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RemovalError {
    #[error(transparent)]
    Docker(#[from] ClientError),
    #[error("container removal task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

impl From<RemovalError> for TestcontainersError {
    fn from(error: RemovalError) -> Self {
        match error {
            RemovalError::Docker(error) => error.into(),
            RemovalError::Task(error) => Self::other(error),
        }
    }
}

/// The leases stay owned here until all network cleanup has succeeded.
/// Container deletion is never repeated just to retry a failed network DELETE.
#[derive(Clone, Copy)]
pub(crate) enum RemovalMode {
    Normal,
    #[cfg(feature = "watchdog")]
    Watchdog,
}

enum RemovalState {
    Live(Vec<Arc<NetworkLease>>),
    Networks(Vec<Arc<NetworkLease>>),
    Complete,
}

/// Per-container ownership. In the default build no container registry exists.
/// Optional reuse and watchdog indexes hold this same resource, not extra leases.
pub(crate) struct ContainerResource {
    key: ContainerKey,
    client: Arc<Client>,
    policy: CleanupPolicy,
    state: Mutex<RemovalState>,
    normal_removal: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "watchdog")]
    active_removals: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "reusable-containers")]
static REUSABLE: OnceLock<Mutex<HashMap<ContainerKey, Arc<ContainerResource>>>> = OnceLock::new();

impl ContainerResource {
    fn new(
        id: String,
        client: Arc<Client>,
        policy: CleanupPolicy,
        networks: Vec<Arc<NetworkLease>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            key: ContainerKey {
                docker_host: client.endpoint().to_owned(),
                id,
            },
            client,
            policy,
            state: Mutex::new(RemovalState::Live(networks)),
            normal_removal: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(feature = "watchdog")]
            active_removals: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub(crate) fn created(
        id: String,
        client: Arc<Client>,
        policy: CleanupPolicy,
        networks: Vec<Arc<NetworkLease>>,
    ) -> Arc<Self> {
        let resource = Self::new(id, client, policy, networks);
        #[cfg(feature = "reusable-containers")]
        resource.retain_for_reuse();
        #[cfg(feature = "watchdog")]
        crate::watchdog::register(resource.clone(), false);
        resource
    }

    #[cfg(feature = "reusable-containers")]
    fn retain_for_reuse(self: &Arc<Self>) {
        match self.policy {
            CleanupPolicy::OnDrop => {}
            CleanupPolicy::OnInterrupt | CleanupPolicy::Persistent | CleanupPolicy::Keep => {
                let previous = REUSABLE
                    .get_or_init(Mutex::default)
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(self.key.clone(), self.clone());
                drop(previous);
            }
        }
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn existing(
        id: &str,
        client: &Arc<Client>,
        policy: CleanupPolicy,
        networks: &NetworkAttachments,
        primary: Option<&str>,
    ) -> Result<Arc<Self>> {
        let key = ContainerKey {
            docker_host: client.endpoint().to_owned(),
            id: id.to_owned(),
        };
        {
            let registry = REUSABLE
                .get_or_init(Mutex::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(resource) = registry.get(&key) {
                return Ok(resource.clone());
            }
        }
        // A previous inspect may have raced with the last handle's rm(). Never
        // create networks for an inspected candidate, or pin an absent Docker ID.
        if client.inspect_optional(id).await?.is_none() {
            return Err(TestcontainersError::other(ResourceRemoved));
        }
        let leases = networks.managed(client, primary).await;
        let resource = Self::new(id.to_owned(), client.clone(), policy, leases);
        resource.retain_for_reuse();
        #[cfg(feature = "watchdog")]
        crate::watchdog::register(resource.clone(), true);
        Ok(resource)
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn acquire(self: &Arc<Self>) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        if !self.container_present() {
            return Err(TestcontainersError::other(ResourceRemoved));
        }
        let guard = self.normal_removal.clone().lock_owned().await;
        if !self.container_present() {
            return Err(TestcontainersError::other(ResourceRemoved));
        }
        Ok(guard)
    }

    pub(crate) fn finish_startup(&self) -> Result<()> {
        #[cfg(feature = "watchdog")]
        crate::watchdog::commit(self)?;
        Ok(())
    }

    pub(crate) fn policy(&self) -> CleanupPolicy {
        self.policy
    }
    pub(crate) fn id(&self) -> &str {
        &self.key.id
    }
    pub(crate) fn client(&self) -> &Arc<Client> {
        &self.client
    }
    #[cfg(feature = "watchdog")]
    pub(crate) fn key(&self) -> &ContainerKey {
        &self.key
    }

    pub(crate) fn container_present(&self) -> bool {
        matches!(
            *self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            RemovalState::Live(_)
        )
    }

    #[cfg(feature = "watchdog")]
    pub(crate) fn cleanup_pending(&self) -> bool {
        self.active_removals
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
            || matches!(
                *self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                RemovalState::Networks(_)
            )
    }

    /// An attempt is owned by its runtime, not by the caller waiting for it.
    pub(crate) async fn remove(self: &Arc<Self>) -> std::result::Result<(), RemovalError> {
        let resource = self.clone();
        tokio::spawn(async move {
            let _operation = resource.normal_removal.lock().await;
            resource.remove_inner(RemovalMode::Normal).await
        })
        .await?
        .map_err(RemovalError::Docker)
    }

    /// Watchdog must not wait on an operation suspended on a user's runtime.
    /// Docker deletion and local confirmation are idempotent; leases release once.
    #[cfg(feature = "watchdog")]
    pub(crate) async fn remove_for_watchdog(&self) -> std::result::Result<(), ClientError> {
        self.remove_inner(RemovalMode::Watchdog).await
    }

    async fn remove_inner(&self, mode: RemovalMode) -> std::result::Result<(), ClientError> {
        #[cfg(feature = "watchdog")]
        let _attempt = self.removal_intent();
        if self.container_present() {
            match self.client.rm(self.id()).await {
                Ok(()) => {}
                Err(ClientError::RemoveContainer(BollardError::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => {}
                Err(error) => return Err(error),
            }
        }
        let networks = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match std::mem::replace(&mut *state, RemovalState::Complete) {
                RemovalState::Live(networks) | RemovalState::Networks(networks) => {
                    *state = RemovalState::Networks(networks.clone());
                    networks
                }
                RemovalState::Complete => return Ok(()),
            }
        };
        #[cfg(feature = "reusable-containers")]
        if let Some(registry) = REUSABLE.get() {
            let removed = registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.key);
            drop(removed);
        }
        let mut failure = None;
        for network in &networks {
            if let Err(error) = network.release(mode).await {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = RemovalState::Complete;
        #[cfg(feature = "watchdog")]
        crate::watchdog::unregister(&self.key);
        Ok(())
    }

    #[cfg(feature = "watchdog")]
    pub(crate) fn removal_intent(&self) -> RemovalIntent<'_> {
        self.active_removals
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        crate::watchdog::changed();
        RemovalIntent(self)
    }
}

#[cfg(feature = "watchdog")]
pub(crate) struct RemovalIntent<'a>(&'a ContainerResource);

#[cfg(feature = "watchdog")]
impl Drop for RemovalIntent<'_> {
    fn drop(&mut self) {
        self.0
            .active_removals
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        crate::watchdog::changed();
    }
}

impl std::fmt::Debug for ContainerResource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContainerResource")
            .field("id", &self.id())
            .field("policy", &self.policy)
            .finish()
    }
}

#[cfg(test)]
mod tests;
