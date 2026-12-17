use std::sync::{Arc, Mutex};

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
    state: Mutex<ResourceState>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

struct ResourceState {
    present: bool,
    networks: Vec<Arc<NetworkLease>>,
}

/// Serializes ordinary removal, including stopping and draining log consumers.
pub(crate) struct ContainerRemoval<'a> {
    resource: &'a ContainerResource,
    _operation: tokio::sync::MutexGuard<'a, ()>,
}

impl ContainerRemoval<'_> {
    pub(crate) async fn remove(self) -> std::result::Result<(), ClientError> {
        self.resource.delete_container().await?;
        self.resource.confirm_removed().await
    }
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
            state: Mutex::new(ResourceState {
                present: true,
                networks,
            }),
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
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .present
    }
    pub(crate) fn ownership_released(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.present && state.networks.iter().all(|network| network.released())
    }

    #[cfg(all(test, feature = "reusable-containers"))]
    pub(crate) fn network_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .networks
            .len()
    }

    #[cfg(test)]
    pub(crate) async fn remove(&self) -> std::result::Result<(), ClientError> {
        self.removal().await.remove().await
    }

    pub(crate) async fn removal(&self) -> ContainerRemoval<'_> {
        ContainerRemoval {
            resource: self,
            _operation: self.operation.lock().await,
        }
    }

    /// Publish ownership before connecting an attachment or while adopting it.
    /// A concurrent confirmed removal rejects ownership of any later lease.
    pub(crate) fn retain_network(
        &self,
        network: NetworkLease,
    ) -> std::result::Result<(), NetworkLease> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.present {
            return Err(network);
        }
        if !state
            .networks
            .iter()
            .any(|existing| existing.same_network(&network))
        {
            state.networks.push(Arc::new(network));
        } else {
            // Keep the original lease protected until the duplicate is gone.
            drop(network);
        }
        Ok(())
    }

    fn removed_networks(&self) -> Vec<Arc<NetworkLease>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.present = false;
        state.networks.clone()
    }

    /// Call only after Docker confirms this ID is absent (DELETE or inspect).
    /// A failed network DELETE ends that best-effort attempt: it never becomes
    /// an obligation for the next container that happens to use the same name.
    pub(crate) async fn confirm_removed(&self) -> std::result::Result<(), ClientError> {
        let networks = self.removed_networks();
        let results =
            futures::future::join_all(networks.iter().map(|network| network.release())).await;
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
                Err(
                    error @ ClientError::RemoveContainer(BollardError::DockerResponseServerError {
                        ..
                    }),
                ) => return Err(error),
                Err(error) => {
                    // A lost response does not prove DELETE failed. Only a
                    // 404 for this exact ID proves its leases can be released.
                    if !matches!(
                        self.client.inspect(self.id()).await,
                        Err(ClientError::InspectContainer(
                            BollardError::DockerResponseServerError {
                                status_code: 404,
                                ..
                            }
                        ))
                    ) {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    /// Independent container deletion never waits for a caller-runtime operation.
    /// A busy network is left to that operation rather than bypassing ownership
    /// synchronization. Interrupt cleanup is bounded and best effort.
    pub(crate) async fn try_remove(&self) -> std::result::Result<bool, ClientError> {
        self.delete_container().await?;
        let networks = self.removed_networks();
        let results =
            futures::future::join_all(networks.iter().map(|network| network.try_release())).await;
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
