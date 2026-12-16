use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, OnceLock, Weak},
};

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
    ) -> Result<Vec<Arc<Network>>, ClientError> {
        let mut guards = Vec::new();
        for network in &self.0 {
            if !network.is_mode() {
                if let Some(guard) = Network::new(&network.name, client.clone()).await? {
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

#[derive(Default)]
struct NetworkRegistry {
    created: HashMap<(String, String), Weak<Network>>,
    // A successful reusable container owns these guards even without a handle.
    #[cfg(feature = "reusable-containers")]
    retained: HashMap<(String, String), Vec<Arc<Network>>>,
}

static NETWORKS: OnceLock<Mutex<NetworkRegistry>> = OnceLock::new();

fn networks() -> &'static Mutex<NetworkRegistry> {
    NETWORKS.get_or_init(|| Mutex::new(NetworkRegistry::default()))
}

pub(crate) struct Network {
    name: String,
    id: String,
    client: Arc<Client>,
}

impl Network {
    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn retain(client: &Client, container: &str, guards: &[Arc<Self>]) {
        if guards.is_empty() {
            return;
        }
        networks()
            .lock()
            .await
            .retained
            .entry((
                client.config.docker_host().into_owned(),
                container.to_owned(),
            ))
            .or_insert_with(|| guards.to_vec());
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) async fn release(client: &Client, container: &str) {
        let guards = networks().lock().await.retained.remove(&(
            client.config.docker_host().into_owned(),
            container.to_owned(),
        ));
        // Drop guards outside the registry lock: network cleanup takes it too.
        drop(guards);
    }

    /// Interrupt cleanup cannot rely on handle destructors: signal termination
    /// skips them. Preserve networks still retained by surviving reusable owners.
    #[cfg(feature = "watchdog")]
    pub(crate) async fn remove_after_interrupt(client: &Client) {
        let candidates: Vec<_> = {
            let registry = networks().lock().await;
            registry
                .created
                .iter()
                .filter(|((host, _), _)| host == client.config.docker_host().as_ref())
                .filter_map(|(_, weak)| weak.upgrade())
                .filter(|_network| {
                    #[cfg(feature = "reusable-containers")]
                    {
                        !registry
                            .retained
                            .values()
                            .flatten()
                            .any(|retained| Arc::ptr_eq(retained, _network))
                    }
                    #[cfg(not(feature = "reusable-containers"))]
                    true
                })
                .collect()
        };
        for network in candidates {
            if let Err(error) = client.remove_network(&network.id).await {
                log::error!(
                    "Failed to remove network {} on interrupt: {error}",
                    network.name
                );
            }
        }
    }

    pub(crate) async fn new(
        name: impl Into<String>,
        client: Arc<Client>,
    ) -> Result<Option<Arc<Self>>, ClientError> {
        let name = name.into();
        let key = (client.config.docker_host().into_owned(), name.clone());
        let mut guard = networks().lock().await;
        let network = if let Some(network) = guard.created.get(&key).and_then(Weak::upgrade) {
            network
        } else {
            if client.network_exists(&name).await? {
                // Networks already exists and created outside the testcontainers
                return Ok(None);
            }

            let id = client.create_network(&name).await?;

            let created = Arc::new(Self {
                name: name.clone(),
                id,
                client,
            });

            guard.created.insert(key, Arc::downgrade(&created));

            created
        };

        Ok(Some(network))
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        if self.client.config.command() == env::Command::Remove {
            let client = self.client.clone();
            let name = self.name.clone();
            let id = self.id.clone();
            let key = (client.config.docker_host().into_owned(), name.clone());

            let drop_task = async move {
                log::trace!("Drop was called for network {name}, cleaning up");
                let mut guard = networks().lock().await;

                // check the strong count under the lock to avoid any possible race-conditions.
                let is_network_in_use = guard
                    .created
                    .get(&key)
                    .filter(|weak| weak.strong_count() > 0)
                    .is_some();

                if is_network_in_use {
                    log::trace!("Network {name} was not dropped because it is still in use");
                } else {
                    guard.created.remove(&key);
                    match client.remove_network(&id).await {
                        Ok(_) => {
                            log::trace!("Network {name} was successfully dropped");
                        }
                        Err(_) => {
                            log::error!("Failed to remove network {name} on drop");
                        }
                    }
                }
            };

            async_drop::async_drop(drop_task);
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
