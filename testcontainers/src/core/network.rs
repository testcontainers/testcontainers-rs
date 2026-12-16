use std::{
    collections::HashMap,
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, OnceLock, Weak,
    },
};

use bollard::errors::Error as BollardError;
use tokio::sync::Mutex;

use crate::core::{
    async_drop,
    cleanup::RemovalMode,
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

    pub(crate) async fn resolve(
        &self,
        client: &Arc<Client>,
        primary: Option<&str>,
    ) -> Result<Vec<Arc<NetworkLease>>, ClientError> {
        let mut guards = Vec::new();
        for network in self.effective(primary) {
            if let Some(guard) = NetworkLease::acquire(&network.name, client.clone()).await? {
                guards.push(Arc::new(guard));
            }
        }
        if let Some(primary) = self.additional_primary(primary) {
            if let Some(guard) = NetworkLease::managed(primary, client.clone()).await {
                guards.push(Arc::new(guard));
            }
        }
        Ok(guards)
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn managed(
        &self,
        client: &Arc<Client>,
        primary: Option<&str>,
    ) -> Vec<Arc<NetworkLease>> {
        let mut guards = Vec::new();
        for network in self.effective(primary) {
            if let Some(guard) = NetworkLease::managed(&network.name, client.clone()).await {
                guards.push(Arc::new(guard));
            }
        }
        if let Some(primary) = self.additional_primary(primary) {
            if let Some(guard) = NetworkLease::managed(primary, client.clone()).await {
                guards.push(Arc::new(guard));
            }
        }
        guards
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
            if !networks.contains_key(primary) {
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

#[derive(Debug)]
enum NetworkSlot {
    Vacant,
    Live(Weak<Network>),
    Removing(Arc<NetworkRemoval>),
}

impl NetworkSlot {
    fn idle(&self) -> bool {
        match self {
            Self::Vacant => true,
            Self::Live(network) => network.strong_count() == 0,
            Self::Removing(removal) => removal.done.load(Ordering::Acquire),
        }
    }
}

#[derive(Default)]
struct NetworkRegistry {
    slots: HashMap<NetworkKey, Arc<Mutex<NetworkSlot>>>,
}

static NETWORKS: OnceLock<StdMutex<NetworkRegistry>> = OnceLock::new();

#[derive(Debug)]
struct SlotHandle {
    key: NetworkKey,
    slot: Arc<Mutex<NetworkSlot>>,
}

impl NetworkRegistry {
    fn slot(key: NetworkKey, create: bool) -> Option<SlotHandle> {
        let mut registry = NETWORKS
            .get_or_init(StdMutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = if create {
            registry
                .slots
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(NetworkSlot::Vacant)))
                .clone()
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
        // O(1) retirement. A waiter or owner holds another Arc, so its operation
        // lock cannot be replaced. Pending failed deletion remains discoverable.
        if Arc::strong_count(&self.slot) == 2 && self.slot.try_lock().is_ok_and(|slot| slot.idle())
        {
            registry.slots.remove(&self.key);
        }
    }
}

/// Passive shared metadata; a lease is held independently by each container.
struct Network {
    name: String,
    id: String,
    client: Arc<Client>,
}

#[derive(Debug)]
struct NetworkRemoval {
    network: Network,
    done: AtomicBool,
    normal: Mutex<()>,
}

impl NetworkRemoval {
    async fn run(&self, mode: RemovalMode) -> Result<(), ClientError> {
        let _operation = match mode {
            RemovalMode::Normal => Some(self.normal.lock().await),
            #[cfg(feature = "watchdog")]
            RemovalMode::Watchdog => None,
        };
        if !self.done.load(Ordering::Acquire) {
            match self.network.client.remove_network(&self.network.id).await {
                Ok(()) => {}
                Err(ClientError::RemoveNetwork(BollardError::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => {}
                Err(error) => return Err(error),
            }
            self.done.store(true, Ordering::Release);
        }
        Ok(())
    }
}

#[derive(Debug)]
enum LeaseState {
    Owned {
        network: Arc<Network>,
        slot: SlotHandle,
    },
    Removing {
        removal: Arc<NetworkRemoval>,
        slot: SlotHandle,
    },
    Released,
}

/// Shared handles to this value refer to one container's ownership. They do not
/// add owners of the network. Only acquisition creates a new network owner.
#[derive(Debug)]
pub(crate) struct NetworkLease {
    state: StdMutex<LeaseState>,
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
        let key = Self::key(name.into(), &client);
        let Some(slot) = NetworkRegistry::slot(key, true) else {
            unreachable!("slot creation is enabled")
        };
        loop {
            let mut current = slot.slot.lock().await;
            let network = match &*current {
                NetworkSlot::Live(network) => network.upgrade(),
                NetworkSlot::Vacant => None,
                NetworkSlot::Removing(removal) => {
                    let removal = removal.clone();
                    drop(current);
                    removal.run(RemovalMode::Normal).await?;
                    let mut current = slot.slot.lock().await;
                    if matches!(&*current, NetworkSlot::Removing(active) if Arc::ptr_eq(active, &removal))
                    {
                        *current = NetworkSlot::Vacant;
                    }
                    continue;
                }
            };
            let network = if let Some(network) = network {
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
                *current = NetworkSlot::Live(Arc::downgrade(&network));
                network
            };
            drop(current);
            return Ok(Some(Self {
                state: StdMutex::new(LeaseState::Owned { network, slot }),
            }));
        }
    }

    /// Borrowing an existing container must never create or adopt a network.
    async fn managed(name: &str, client: Arc<Client>) -> Option<Self> {
        let slot = NetworkRegistry::slot(Self::key(name.to_owned(), &client), false)?;
        let current = slot.slot.lock().await;
        let network = match &*current {
            NetworkSlot::Live(network) => network.upgrade()?,
            NetworkSlot::Vacant | NetworkSlot::Removing(_) => return None,
        };
        drop(current);
        Some(Self {
            state: StdMutex::new(LeaseState::Owned { network, slot }),
        })
    }

    pub(crate) async fn release(&self, mode: RemovalMode) -> Result<(), ClientError> {
        let removal = {
            let action = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &*state {
                    LeaseState::Released => ReleaseAction::Done,
                    LeaseState::Removing { removal, .. } => ReleaseAction::Remove(removal.clone()),
                    LeaseState::Owned { slot, .. } => ReleaseAction::Lock(slot.slot.clone()),
                }
            };
            match action {
                ReleaseAction::Done => return Ok(()),
                ReleaseAction::Remove(removal) => removal,
                ReleaseAction::Lock(operation) => {
                    let mut current = operation.lock().await;
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match std::mem::replace(&mut *state, LeaseState::Released) {
                        LeaseState::Released => return Ok(()),
                        LeaseState::Removing { removal, slot } => {
                            *state = LeaseState::Removing {
                                removal: removal.clone(),
                                slot,
                            };
                            removal
                        }
                        LeaseState::Owned { network, slot } => {
                            let Some(network) = Arc::into_inner(network) else {
                                return Ok(());
                            };
                            if network.client.config.command() == env::Command::Keep {
                                return Ok(());
                            }
                            let removal = Arc::new(NetworkRemoval {
                                network,
                                done: AtomicBool::new(false),
                                normal: Mutex::new(()),
                            });
                            *current = NetworkSlot::Removing(removal.clone());
                            *state = LeaseState::Removing {
                                removal: removal.clone(),
                                slot,
                            };
                            removal
                        }
                    }
                }
            }
        };
        removal.run(mode).await?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(&*state, LeaseState::Removing { removal: active, .. } if Arc::ptr_eq(active, &removal))
        {
            *state = LeaseState::Released;
        }
        Ok(())
    }
}

enum ReleaseAction {
    Done,
    Remove(Arc<NetworkRemoval>),
    Lock(Arc<Mutex<NetworkSlot>>),
}

impl Drop for NetworkLease {
    fn drop(&mut self) {
        let state = std::mem::replace(
            self.state
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            LeaseState::Released,
        );
        let release = match &state {
            LeaseState::Owned { network, .. } => {
                network.client.config.command() == env::Command::Remove
            }
            LeaseState::Removing { removal, .. } => !removal.done.load(Ordering::Acquire),
            LeaseState::Released => false,
        };
        if release {
            // Fallback before a container takes ownership. Failed deletion stays
            // in its slot for retry; this fallback itself makes only one attempt.
            async_drop::async_drop(async move {
                let lease = Self {
                    state: StdMutex::new(state),
                };
                if let Err(error) = lease.release(RemovalMode::Normal).await {
                    log::error!("Failed to release network: {error}");
                }
                *lease
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = LeaseState::Released;
            });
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
