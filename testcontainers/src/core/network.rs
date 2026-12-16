use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak},
};

use bollard::errors::Error as BollardError;
use tokio::sync::Mutex;

use crate::core::{
    async_drop,
    client::{Client, ClientError},
    env,
};

/// Configuration of one container's attachment to a named network.
/// Cloning this value copies its aliases; sharing a network name does not share aliases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkAttachment {
    name: String,
    aliases: Vec<String>,
}

impl NetworkAttachment {
    /// Describes an attachment; no Docker resources are created until startup.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
        }
    }
    /// The network name or legacy Docker network mode.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Explicit aliases on this attachment; Docker may report additional implicit names.
    pub fn aliases(&self) -> &[String] {
        &self.aliases
    }
    /// Adds one alias, ignoring duplicates. Does not change the container hostname.
    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        let alias = alias.into();
        if !self.aliases.contains(&alias) {
            self.aliases.push(alias);
        }
        self
    }
    /// Adds aliases for this container on this network, ignoring duplicates.
    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        for alias in aliases {
            self = self.with_alias(alias);
        }
        self
    }
    fn is_mode(&self) -> bool {
        matches!(self.name.as_str(), "default" | "bridge" | "host" | "none")
            || self.name.starts_with("container:")
    }
}
impl From<String> for NetworkAttachment {
    fn from(name: String) -> Self {
        Self::new(name)
    }
}
impl From<&str> for NetworkAttachment {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}
impl From<&String> for NetworkAttachment {
    fn from(name: &String) -> Self {
        Self::new(name)
    }
}
impl From<&NetworkAttachment> for NetworkAttachment {
    fn from(attachment: &NetworkAttachment) -> Self {
        attachment.clone()
    }
}
impl<N, A, S> From<(N, A)> for NetworkAttachment
where
    N: Into<String>,
    A: IntoIterator<Item = S>,
    S: Into<String>,
{
    fn from((name, aliases): (N, A)) -> Self {
        Self::new(name).with_aliases(aliases)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NetworkConfigurationError {
    #[error("network names and aliases must not be empty")]
    EmptyName,
    #[error("network mode {0} cannot be combined with other networks")]
    MixedMode(String),
    #[error("network mode {0} does not support aliases")]
    UnsupportedAliases(String),
    #[error("container network mode requires a container name or ID")]
    MissingContainer,
}

#[derive(Debug, thiserror::Error)]
pub enum NetworkReuseError {
    #[error("reusable container is not attached to network {0}")]
    MissingNetwork(String),
    #[error("reusable container is missing requested aliases on network {network}: {aliases:?}")]
    MissingAliases {
        network: String,
        aliases: Vec<String>,
    },
}

#[derive(Debug, Default, Clone)]
pub(crate) struct NetworkAttachments(Vec<NetworkAttachment>);
impl NetworkAttachments {
    pub(crate) fn as_slice(&self) -> &[NetworkAttachment] {
        &self.0
    }
    pub(crate) fn first_name(&self) -> Option<&str> {
        self.0.first().map(NetworkAttachment::name)
    }
    pub(crate) fn add(&mut self, attachment: NetworkAttachment) {
        if let Some(existing) = self.0.iter_mut().find(|item| item.name == attachment.name) {
            for alias in attachment.aliases {
                if !existing.aliases.contains(&alias) {
                    existing.aliases.push(alias);
                }
            }
        } else {
            self.0.push(attachment);
        }
    }
    pub(crate) fn replace(
        &mut self,
        networks: impl IntoIterator<Item = impl Into<NetworkAttachment>>,
    ) {
        self.0.clear();
        for network in networks {
            self.add(network.into());
        }
    }
    pub(crate) fn validate(&self) -> Result<(), NetworkConfigurationError> {
        for network in &self.0 {
            if network.name.is_empty() || network.aliases.iter().any(String::is_empty) {
                return Err(NetworkConfigurationError::EmptyName);
            }
            if network.name == "container:" {
                return Err(NetworkConfigurationError::MissingContainer);
            }
            if network.is_mode() {
                if self.0.len() > 1 {
                    return Err(NetworkConfigurationError::MixedMode(network.name.clone()));
                }
                if !network.aliases.is_empty() {
                    return Err(NetworkConfigurationError::UnsupportedAliases(
                        network.name.clone(),
                    ));
                }
            }
        }
        Ok(())
    }
    pub(crate) async fn resolve(
        &self,
        client: &Arc<Client>,
    ) -> Result<Vec<NetworkLease>, ClientError> {
        let mut guards = Vec::new();
        for network in &self.0 {
            if !network.is_mode() {
                if let Some(guard) = NetworkLease::acquire(&network.name, client.clone()).await? {
                    guards.push(guard);
                }
            }
        }
        Ok(guards)
    }
    pub(crate) fn configure_network_mode(&self, config: &mut bollard::models::ContainerCreateBody) {
        if let Some(first) = self.0.first() {
            if let Some(host) = config.host_config.as_mut() {
                host.network_mode = Some(first.name.clone());
            }
        }
    }
    pub(crate) fn endpoint_config(
        &self,
        primary_network: Option<&str>,
    ) -> Option<bollard::models::NetworkingConfig> {
        use bollard::models::{EndpointSettings, NetworkingConfig};
        self.0
            .iter()
            .find(|network| Some(network.name()) == primary_network && !network.is_mode())
            .map(|network| NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    network.name.clone(),
                    EndpointSettings {
                        aliases: Some(network.aliases.clone()),
                        ..Default::default()
                    },
                )])),
            })
    }
    pub(crate) async fn connect_remaining(
        &self,
        client: &Client,
        container: &str,
        primary_network: Option<&str>,
    ) -> Result<(), ClientError> {
        for network in self
            .0
            .iter()
            .skip(1)
            .filter(|network| Some(network.name()) != primary_network)
        {
            client
                .connect_network(&network.name, container, &network.aliases)
                .await?;
        }
        Ok(())
    }
    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn verify_reuse(
        &self,
        client: &Client,
        container: &str,
    ) -> Result<(), ClientError> {
        if self.0.iter().all(NetworkAttachment::is_mode) {
            return Ok(());
        }
        let inspected = client.inspect(container).await?;
        let networks = inspected
            .network_settings
            .and_then(|s| s.networks)
            .unwrap_or_default();
        for requested in &self.0 {
            let endpoint = networks
                .get(&requested.name)
                .ok_or_else(|| NetworkReuseError::MissingNetwork(requested.name.clone()))?;
            let actual = endpoint.aliases.as_deref().unwrap_or_default();
            let missing: Vec<_> = requested
                .aliases
                .iter()
                .filter(|alias| !actual.contains(alias))
                .cloned()
                .collect();
            if !missing.is_empty() {
                return Err(NetworkReuseError::MissingAliases {
                    network: requested.name.clone(),
                    aliases: missing,
                }
                .into());
            }
        }
        Ok(())
    }
}

/// Each name has its own operation lock. The registry itself never spans Docker I/O.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NetworkKey {
    docker_host: String,
    name: String,
}

type NetworkSlot = Mutex<Weak<Network>>;

#[derive(Default)]
struct NetworkRegistry {
    slots: HashMap<NetworkKey, Arc<NetworkSlot>>,
}

static NETWORKS: OnceLock<StdMutex<NetworkRegistry>> = OnceLock::new();

impl NetworkRegistry {
    fn slot(key: &NetworkKey) -> Arc<NetworkSlot> {
        let mut registry = NETWORKS
            .get_or_init(StdMutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Failed or cancelled resolution can leave an empty slot. Active
        // owners and operations each hold their own Arc and are never pruned.
        registry.slots.retain(|_, slot| Arc::strong_count(slot) > 1);
        registry.slots.entry(key.clone()).or_default().clone()
    }

    fn forget(key: &NetworkKey, slot: &Arc<NetworkSlot>) {
        let mut registry = NETWORKS
            .get_or_init(StdMutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The map and the completed operation are the only users. A waiter keeps
        // its own Arc, so it cannot accidentally move to a different operation lock.
        if Arc::strong_count(slot) == 2 {
            registry.slots.remove(key);
        }
    }
}

/// Passive network metadata. Dropping an Arc never performs Docker I/O.
struct Network {
    name: String,
    id: String,
    client: Arc<Client>,
}

/// One independent owner of a managed network. Multiple containers and tests
/// may own the same network; Weak lookup does not keep an unused network alive.
#[derive(Debug)]
pub(crate) struct NetworkLease(Option<NetworkOwner>);

#[derive(Debug)]
struct NetworkOwner {
    network: Arc<Network>,
    slot: Arc<NetworkSlot>,
    key: NetworkKey,
}

impl NetworkLease {
    pub(crate) async fn acquire(
        name: impl Into<String>,
        client: Arc<Client>,
    ) -> Result<Option<Self>, ClientError> {
        let name = name.into();
        let key = NetworkKey {
            docker_host: client.config.docker_host().into_owned(),
            name: name.clone(),
        };
        let slot = NetworkRegistry::slot(&key);
        let mut current = slot.lock().await;
        let network = if let Some(network) = current.upgrade() {
            network
        } else {
            if client.network_exists(&name).await? {
                // Existing external networks are never adopted for cleanup.
                NetworkRegistry::forget(&key, &slot);
                return Ok(None);
            }
            let id = client.create_network(&name).await?;
            let network = Arc::new(Network { name, id, client });
            *current = Arc::downgrade(&network);
            network
        };
        drop(current);
        Ok(Some(Self(Some(NetworkOwner { network, slot, key }))))
    }
}

impl NetworkOwner {
    async fn release(self) {
        let _operation = self.slot.lock().await;
        // Unlike try_unwrap followed by Drop, into_inner safely hands the last
        // owner the value even when several owners release concurrently.
        if let Some(network) = Arc::into_inner(self.network) {
            if network.client.config.command() == env::Command::Remove {
                match network.client.remove_network(&network.id).await {
                    Ok(()) => log::trace!("Removed managed network {}", network.name),
                    Err(ClientError::RemoveNetwork(BollardError::DockerResponseServerError {
                        status_code: 404,
                        ..
                    })) => {}
                    Err(error) => {
                        log::error!("Failed to remove managed network {}: {error}", network.name)
                    }
                }
            }
            NetworkRegistry::forget(&self.key, &self.slot);
        }
    }
}

impl NetworkLease {
    pub(crate) async fn release(mut self) {
        if let Some(owner) = self.0.take() {
            owner.release().await;
        }
    }
}

impl Drop for NetworkLease {
    fn drop(&mut self) {
        // Fallback for cancelled network resolution, before a container ID exists.
        // Normal removal takes the owner and awaits release explicitly.
        if let Some(owner) = self.0.take() {
            async_drop::async_drop(owner.release());
        }
    }
}

impl fmt::Debug for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Network")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish()
    }
}

#[cfg(test)]
mod tests;
