use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak},
};

use bollard::errors::Error as BollardError;
use tokio::sync::Mutex;

use crate::core::{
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
        Self::is_mode_name(&self.name)
    }

    fn is_mode_name(name: &str) -> bool {
        matches!(name, "default" | "bridge" | "host" | "none") || name.starts_with("container:")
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
    fn effective<'a>(
        &'a self,
        primary: Option<&'a str>,
    ) -> impl Iterator<Item = &'a NetworkAttachment> + 'a {
        self.0
            .iter()
            .enumerate()
            .filter(move |(index, attachment)| *index != 0 || Some(attachment.name()) == primary)
            .map(|(_, attachment)| attachment)
            .filter(|attachment| !attachment.is_mode())
    }

    fn additional_primary<'a>(&self, primary: Option<&'a str>) -> Option<&'a str> {
        primary.filter(|name| {
            !NetworkAttachment::is_mode_name(name)
                && self.0.iter().all(|attachment| attachment.name() != *name)
        })
    }

    pub(crate) async fn resolve_into(
        &self,
        client: &Arc<Client>,
        primary: Option<&str>,
        guards: &mut Vec<Arc<NetworkLease>>,
    ) -> Result<(), ClientError> {
        for network in self.effective(primary) {
            if let Some(guard) = NetworkLease::acquire(&network.name, client.clone()).await? {
                guards.push(Arc::new(guard));
            }
        }
        if let Some(primary) = self.additional_primary(primary) {
            if let Some(guard) = NetworkLease::managed(primary, client.clone()).await? {
                guards.push(Arc::new(guard));
            }
        }
        Ok(())
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn managed(
        &self,
        client: &Arc<Client>,
        primary: Option<&str>,
    ) -> Result<Vec<Arc<NetworkLease>>, ClientError> {
        let mut guards = Vec::new();
        for network in self.effective(primary) {
            if let Some(guard) = NetworkLease::managed(&network.name, client.clone()).await? {
                guards.push(Arc::new(guard));
            }
        }
        if let Some(primary) = self.additional_primary(primary) {
            if let Some(guard) = NetworkLease::managed(primary, client.clone()).await? {
                guards.push(Arc::new(guard));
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
        primary: Option<&str>,
    ) -> Result<(), ClientError> {
        if self.effective(primary).next().is_none() && self.additional_primary(primary).is_none() {
            return Ok(());
        }
        let inspected = client.inspect(container).await?;
        let networks = inspected
            .network_settings
            .and_then(|s| s.networks)
            .unwrap_or_default();
        for requested in self.effective(primary) {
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
        if let Some(primary) = self.additional_primary(primary) {
            if !networks.contains_key(primary)
                && !networks
                    .values()
                    .any(|endpoint| endpoint.network_id.as_deref() == Some(primary))
            {
                return Err(NetworkReuseError::MissingNetwork(primary.to_owned()).into());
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

#[derive(Default)]
struct NetworkRegistry {
    slots: HashMap<NetworkKey, Arc<Mutex<Weak<Network>>>>,
}

static NETWORKS: OnceLock<StdMutex<NetworkRegistry>> = OnceLock::new();

#[derive(Debug)]
struct SlotHandle {
    key: NetworkKey,
    slot: Arc<Mutex<Weak<Network>>>,
}

impl NetworkRegistry {
    fn slot(key: NetworkKey, create: bool) -> Option<SlotHandle> {
        let mut registry = NETWORKS
            .get_or_init(StdMutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = if create {
            registry.slots.entry(key.clone()).or_default().clone()
        } else {
            registry.slots.get(&key)?.clone()
        };
        Some(SlotHandle { key, slot })
    }
}

impl Drop for SlotHandle {
    fn drop(&mut self) {
        let mut registry = NETWORKS
            .get_or_init(StdMutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Owners and waiters retain the slot. No I/O or registry scan in Drop.
        if Arc::strong_count(&self.slot) == 2
            && self
                .slot
                .try_lock()
                .is_ok_and(|network| network.strong_count() == 0)
        {
            registry.slots.remove(&self.key);
        }
    }
}

/// Passive shared metadata; cleanup is performed explicitly by the owner.
struct Network {
    name: String,
    id: String,
    client: Arc<Client>,
}

/// One container's ownership. Cloning an Arc to this lease adds no network owner.
#[derive(Debug)]
pub(crate) struct NetworkLease {
    state: StdMutex<Option<Arc<Network>>>,
    slot: SlotHandle,
}

impl NetworkLease {
    fn key(name: String, client: &Client) -> NetworkKey {
        NetworkKey {
            docker_host: client.endpoint().to_owned(),
            name,
        }
    }

    pub(crate) async fn acquire(
        name: impl Into<String>,
        client: Arc<Client>,
    ) -> Result<Option<Self>, ClientError> {
        let slot = NetworkRegistry::slot(Self::key(name.into(), &client), true)
            .expect("slot creation is enabled");
        let mut current = slot.slot.lock().await;
        let cached = if let Some(network) = current.upgrade() {
            match client.inspect_network(&network.id).await {
                Ok(_) => Some(network),
                Err(ClientError::InspectNetwork(BollardError::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => {
                    *current = Weak::new();
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let network = if let Some(network) = cached {
            network
        } else {
            if client.network_exists(&slot.key.name).await? {
                return Ok(None);
            }
            let id = client.create_network(&slot.key.name).await?;
            let network = Arc::new(Network {
                name: slot.key.name.clone(),
                id,
                client,
            });
            *current = Arc::downgrade(&network);
            network
        };
        drop(current);
        Ok(Some(Self {
            state: StdMutex::new(Some(network)),
            slot,
        }))
    }

    /// Existing containers may share managed ownership, but never create networks.
    async fn managed(name: &str, client: Arc<Client>) -> Result<Option<Self>, ClientError> {
        let key = Self::key(name.to_owned(), &client);
        let slot = if let Some(slot) = NetworkRegistry::slot(key, false) {
            slot
        } else {
            // Docker accepts a network ID in NetworkMode; the cache is keyed by name.
            let inspected = match client.inspect_network(name).await {
                Ok(inspected) => inspected,
                Err(ClientError::InspectNetwork(BollardError::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => return Ok(None),
                Err(error) => return Err(error),
            };
            let Some(name) = inspected.name else {
                return Ok(None);
            };
            let Some(slot) = NetworkRegistry::slot(Self::key(name, &client), false) else {
                return Ok(None);
            };
            slot
        };
        let current = slot.slot.lock().await;
        let Some(network) = current.upgrade() else {
            return Ok(None);
        };
        drop(current);
        Ok(Some(Self {
            state: StdMutex::new(Some(network)),
            slot,
        }))
    }

    pub(crate) fn released(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
    }

    pub(crate) async fn release(&self) -> Result<(), ClientError> {
        if self.released() {
            return Ok(());
        }
        let mut current = self.slot.slot.lock().await;
        self.release_locked(&mut current).await
    }

    /// Signal cleanup never waits for an operation on a suspended caller runtime.
    pub(crate) async fn try_release(&self) -> Result<bool, ClientError> {
        if self.released() {
            return Ok(true);
        }
        let Ok(mut current) = self.slot.slot.try_lock() else {
            return Ok(false);
        };
        self.release_locked(&mut current).await?;
        Ok(true)
    }

    async fn release_locked(&self, current: &mut Weak<Network>) -> Result<(), ClientError> {
        let network = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let is_current = network
            .as_ref()
            .is_some_and(|network| Weak::ptr_eq(current, &Arc::downgrade(network)));
        let Some(network) = network.and_then(Arc::into_inner) else {
            return Ok(());
        };
        if is_current {
            *current = Weak::new();
        }
        if network.client.config.command() == env::Command::Keep {
            return Ok(());
        }
        // Keep this name's gate through the attempt, but retain no failed work.
        // A future start inspects a surviving network and treats it as external.
        match network.client.remove_network(&network.id).await {
            Ok(()) => Ok(()),
            Err(ClientError::RemoveNetwork(BollardError::DockerResponseServerError {
                status_code: 404,
                ..
            })) => Ok(()),
            Err(error) => Err(error),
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
