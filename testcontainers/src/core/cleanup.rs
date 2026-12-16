use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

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
struct ContainerKey {
    docker_host: String,
    id: String,
}

#[derive(Clone, Copy)]
enum StartupState {
    Starting,
    Ready,
}

struct RegisteredContainer {
    resource: Arc<ContainerResource>,
    startup: StartupState,
    networks: Vec<NetworkLease>,
}

/// Only metadata is protected here. No Docker I/O or resource destructors run
/// while holding this lock. Interrupt selection and startup commit share it.
#[derive(Default)]
struct ContainerRegistry {
    shutting_down: bool,
    containers: HashMap<ContainerKey, RegisteredContainer>,
}

static CONTAINERS: OnceLock<Mutex<ContainerRegistry>> = OnceLock::new();

impl ContainerRegistry {
    fn lock() -> std::sync::MutexGuard<'static, Self> {
        CONTAINERS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn ensure_running(&self) -> Result<()> {
        if self.shutting_down {
            return Err(TestcontainersError::other(StartupInterrupted));
        }
        Ok(())
    }

    fn finish_startup(&mut self, resource: &ContainerResource) -> Result<()> {
        self.ensure_running()?;
        let entry = self
            .containers
            .get_mut(&resource.key)
            .ok_or_else(|| TestcontainersError::other(StartupInterrupted))?;
        if !std::ptr::eq(entry.resource.as_ref(), resource) {
            return Err(TestcontainersError::other(StartupInterrupted));
        }
        entry.startup = StartupState::Ready;
        Ok(())
    }

    #[cfg(feature = "watchdog")]
    fn begin_shutdown(&mut self) -> Vec<Arc<ContainerResource>> {
        self.shutting_down = true;
        self.containers
            .values()
            .filter(|entry| match entry.startup {
                StartupState::Starting => entry.resource.policy.remove_on_failed_start(),
                StartupState::Ready => entry.resource.policy.remove_on_interrupt(),
            })
            .map(|entry| entry.resource.clone())
            .collect()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("container startup interrupted by process cleanup")]
struct StartupInterrupted;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RemovalError {
    #[error(transparent)]
    Docker(#[from] ClientError),
    #[error("container removal task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

#[derive(Clone, Copy)]
enum RemovalState {
    Pending,
    Complete,
}

impl From<RemovalError> for TestcontainersError {
    fn from(error: RemovalError) -> Self {
        match error {
            RemovalError::Docker(error) => error.into(),
            RemovalError::Task(error) => Self::other(error),
        }
    }
}

/// A Docker resource outlives any particular user handle. The registry holds
/// its network ownership until confirmed removal, including for reusable containers.
/// This type has no I/O in Drop; snapshots and task cancellation can drop Arcs freely.
pub(crate) struct ContainerResource {
    key: ContainerKey,
    client: Arc<Client>,
    policy: CleanupPolicy,
    removal: tokio::sync::Mutex<RemovalState>,
}

impl ContainerResource {
    pub(crate) fn ensure_running() -> Result<()> {
        ContainerRegistry::lock().ensure_running()
    }

    pub(crate) fn created(
        id: String,
        client: Arc<Client>,
        policy: CleanupPolicy,
        networks: Vec<NetworkLease>,
    ) -> Arc<Self> {
        Self::register(id, client, policy, networks, StartupState::Starting)
    }

    fn register(
        id: String,
        client: Arc<Client>,
        policy: CleanupPolicy,
        networks: Vec<NetworkLease>,
        startup: StartupState,
    ) -> Arc<Self> {
        let key = ContainerKey {
            docker_host: client.config.docker_host().into_owned(),
            id,
        };
        let resource = Arc::new(Self {
            key: key.clone(),
            client,
            policy,
            removal: tokio::sync::Mutex::new(RemovalState::Pending),
        });
        // Initial creation returns a new Docker ID. Existing acquisitions are
        // serialized by the reuse coordinator and first look up this same key.
        let previous = ContainerRegistry::lock().containers.insert(
            key,
            RegisteredContainer {
                resource: resource.clone(),
                startup,
                networks,
            },
        );
        debug_assert!(
            previous.is_none(),
            "a Docker resource must be registered only once"
        );
        #[cfg(feature = "watchdog")]
        if resource.policy.remove_on_failed_start() {
            crate::watchdog::ensure_started();
        }
        resource
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn existing(
        id: &str,
        client: &Arc<Client>,
        policy: CleanupPolicy,
        networks: &NetworkAttachments,
    ) -> Result<Arc<Self>> {
        let key = ContainerKey {
            docker_host: client.config.docker_host().into_owned(),
            id: id.to_owned(),
        };
        {
            let registry = ContainerRegistry::lock();
            registry.ensure_running()?;
            if let Some(entry) = registry.containers.get(&key) {
                return Ok(entry.resource.clone());
            }
        }
        let networks = networks.resolve(client).await?;
        // An existing container remains owned even if acquisition subsequently
        // fails readiness. A borrower never acquires rollback authority.
        let resource = Self::register(
            id.to_owned(),
            client.clone(),
            policy,
            networks,
            StartupState::Ready,
        );
        Self::ensure_running()?;
        Ok(resource)
    }

    pub(crate) fn finish_startup(&self) -> Result<()> {
        ContainerRegistry::lock().finish_startup(self)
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
    pub(crate) fn begin_shutdown() -> Vec<Arc<Self>> {
        ContainerRegistry::lock().begin_shutdown()
    }

    /// An owned task serializes removal for this resource. Cancelling a waiter
    /// does not cancel cleanup, and escalation waits for any in-flight removal.
    /// After a failed attempt another caller may retry with the original error type.
    pub(crate) async fn remove(self: &Arc<Self>) -> std::result::Result<(), RemovalError> {
        let resource = self.clone();
        tokio::spawn(async move { resource.remove_inner().await })
            .await?
            .map_err(RemovalError::Docker)
    }

    async fn remove_inner(&self) -> std::result::Result<(), ClientError> {
        let mut state = self.removal.lock().await;
        match *state {
            RemovalState::Complete => return Ok(()),
            RemovalState::Pending => {}
        }
        match self.client.rm(self.id()).await {
            Ok(()) => {}
            Err(ClientError::RemoveContainer(BollardError::DockerResponseServerError {
                status_code: 404,
                ..
            })) => {}
            Err(error) => return Err(error),
        }
        // This reconciliation has no await point after confirmed Docker removal.
        let networks = ContainerRegistry::lock()
            .containers
            .remove(&self.key)
            .map(|entry| entry.networks)
            .unwrap_or_default();
        for network in networks {
            network.release().await;
        }
        *state = RemovalState::Complete;
        Ok(())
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
