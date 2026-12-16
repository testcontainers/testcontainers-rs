use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use bollard::errors::Error as BollardError;

#[cfg(feature = "reusable-containers")]
use super::error::{Result, TestcontainersError};
use super::{
    client::{Client, ClientError},
    env::Command,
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

/// Owns one Docker container and its managed network leases. Construction and
/// cleanup have no registry side effects; the runner, reuse storage and optional
/// watchdog decide how long to retain this resource.
pub(crate) struct ContainerResource {
    key: ContainerKey,
    client: Arc<Client>,
    policy: CleanupPolicy,
    present: AtomicBool,
    networks: Vec<Arc<NetworkLease>>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

impl ContainerResource {
    pub(crate) fn new(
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
            present: AtomicBool::new(true),
            networks,
            operation: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn acquire(self: &Arc<Self>) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let guard = self.operation.clone().lock_owned().await;
        if !self.container_present() {
            return Err(TestcontainersError::other(ResourceRemoved));
        }
        Ok(guard)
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
    #[cfg(any(feature = "watchdog", feature = "reusable-containers"))]
    pub(crate) fn key(&self) -> &ContainerKey {
        &self.key
    }
    pub(crate) fn container_present(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }
    #[cfg(any(test, feature = "watchdog"))]
    pub(crate) fn ownership_released(&self) -> bool {
        !self.container_present() && self.networks.iter().all(|network| network.released())
    }

    /// The caller owns the execution lifetime. Public rm() runs this in its
    /// cleanup task; startup/Drop orchestration uses the existing async bridge.
    pub(crate) async fn remove(&self) -> std::result::Result<(), ClientError> {
        let _operation = self.operation.lock().await;
        self.delete_container().await?;
        self.confirm_removed().await
    }

    /// Call only after Docker confirms this ID is absent (DELETE or inspect).
    /// A failed network DELETE ends that best-effort attempt: it never becomes
    /// an obligation for the next container that happens to use the same name.
    pub(crate) async fn confirm_removed(&self) -> std::result::Result<(), ClientError> {
        self.present.store(false, Ordering::Release);
        let results =
            futures::future::join_all(self.networks.iter().map(|network| network.release())).await;
        results.into_iter().collect()
    }

    async fn delete_container(&self) -> std::result::Result<(), ClientError> {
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
        Ok(())
    }

    /// Independent container deletion never waits for a caller-runtime operation.
    /// A busy network is left to that operation rather than bypassing ownership
    /// synchronization. Interrupt cleanup is bounded and best effort.
    #[cfg(feature = "watchdog")]
    pub(crate) async fn remove_for_watchdog(&self) -> std::result::Result<bool, ClientError> {
        self.delete_container().await?;
        self.present.store(false, Ordering::Release);
        let results =
            futures::future::join_all(self.networks.iter().map(|network| network.try_release()))
                .await;
        let mut settled = true;
        let mut failure = None;
        for result in results {
            match result {
                Ok(released) => settled &= released,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(settled)
    }
}

impl std::fmt::Debug for ContainerResource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContainerResource")
            .field("id", &self.id())
            .field("policy", &self.policy)
            .field("present", &self.container_present())
            .finish()
    }
}

#[cfg(test)]
mod tests;
