use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock, Weak},
};

use bollard::{models::ContainerCreateBody, query_parameters::CreateContainerOptions};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::core::NetworkAttachment;

pub(crate) const HASH_LABEL: &str = "org.testcontainers.reuse.hash";
pub(crate) const SCHEMA_LABEL: &str = "org.testcontainers.reuse.version";
pub(crate) const SCHEMA_VERSION: &str = "1";
const BOOKKEEPING_LABELS: [&str; 5] = [
    "org.testcontainers",
    "org.testcontainers.managed-by",
    "org.testcontainers.session-id",
    HASH_LABEL,
    SCHEMA_LABEL,
];

/// Errors that prevent safely finding or preparing a reusable container.
#[derive(Debug, thiserror::Error)]
pub enum ReuseError {
    /// The requested name belongs to a container without the expected identity.
    #[error("container name {name} is occupied by a container with a different or unverified reuse configuration")]
    Conflict { name: String },
    /// Host-port exposure requires a sidecar whose lifetime cannot be reused.
    #[error("reusable containers do not support host port exposure")]
    UnsupportedHostExposure,
    /// The existing container cannot be acquired in its current Docker state.
    #[error("cannot reuse container {id} in state {state}")]
    InvalidState { id: String, state: String },
    /// An earlier initialization in this process did not finish successfully.
    #[error("initialization of reusable container {id} did not finish; remove it before retrying")]
    IncompleteStartup { id: String },
    /// A previous panic poisoned the initialization coordinator.
    #[error("failed to access the reusable container coordinator")]
    CoordinatorPoisoned,
    /// The creation recipe could not be encoded for identity calculation.
    #[error("failed to serialize the reusable container configuration: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Identifies the creation recipe, independently of the process that uses it.
/// Assigned ports and runtime callbacks are not part of this recipe.
pub(crate) struct ReuseIdentity {
    fingerprint: String,
}

impl ReuseIdentity {
    pub(crate) fn new(
        config: &ContainerCreateBody,
        options: Option<&CreateContainerOptions>,
        networks: &[NetworkAttachment],
        copy_digests: &[String],
    ) -> Result<Self, serde_json::Error> {
        let mut config = config.clone();
        let mut options = options.cloned();
        if let Some(name) = options.as_mut().and_then(|options| options.name.as_mut()) {
            *name = normalize_name(name).to_owned();
        }
        if let Some(labels) = config.labels.as_mut() {
            labels.retain(|name, _| !BOOKKEEPING_LABELS.contains(&name.as_str()));
        }
        if config.labels.as_ref().is_some_and(HashMap::is_empty) {
            config.labels = None;
        }
        if let Some(env) = config.env.as_mut() {
            // Request-level variables override image-level variables. Preserve
            // that last-value-wins behavior before removing iteration order.
            let effective: BTreeMap<_, _> = env
                .iter()
                .map(|entry| match entry.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (entry.as_str(), None),
                })
                .collect();
            *env = effective
                .into_iter()
                .map(|(name, value)| match value {
                    Some(value) => format!("{name}={value}"),
                    None => name.to_owned(),
                })
                .collect();
        }
        if let Some(ports) = config.exposed_ports.as_mut() {
            ports.sort();
            ports.dedup();
        }
        if let Some(endpoints) = config
            .networking_config
            .as_mut()
            .and_then(|networking| networking.endpoints_config.as_mut())
        {
            for endpoint in endpoints.values_mut() {
                if let Some(aliases) = endpoint.aliases.as_mut() {
                    aliases.sort();
                    aliases.dedup();
                }
            }
        }
        let networks: Vec<_> = networks
            .iter()
            .map(|network| {
                let mut aliases = network.aliases().to_vec();
                aliases.sort();
                serde_json::json!({ "name": network.name(), "aliases": aliases })
            })
            .collect();
        let recipe = canonicalize(serde_json::json!({
            "version": SCHEMA_VERSION,
            "config": config,
            "options": options,
            "networks": networks,
            "copies": copy_digests,
        }));
        let encoded = serde_json::to_vec(&recipe)?;
        let fingerprint = format!("{:x}", Sha256::digest(encoded));
        Ok(Self { fingerprint })
    }

    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(crate) fn container_name(&self, explicit: Option<&str>, session: Option<&str>) -> String {
        if let Some(name) = explicit.map(normalize_name).filter(|name| !name.is_empty()) {
            return name.to_owned();
        }
        let (scope, digest) = match session {
            Some(session) => {
                let mut digest = Sha256::new();
                digest.update(session.as_bytes());
                digest.update(b"\0");
                digest.update(self.fingerprint.as_bytes());
                ("s", format!("{:x}", digest.finalize()))
            }
            None => ("p", self.fingerprint.clone()),
        };
        // Docker names can be longer, but keeping generated names within a DNS
        // label also makes them usable as network names. Compare the full hash
        // label when accepting an existing container.
        format!("tc-reuse-v1-{scope}-{}", &digest[..48])
    }
}

fn normalize_name(name: &str) -> &str {
    name.strip_prefix('/').unwrap_or(name)
}

/// Sort maps recursively while retaining order-sensitive Docker arrays.
fn canonicalize(value: Value) -> Value {
    match value {
        Value::Object(entries) => {
            let entries: BTreeMap<_, _> = entries.into_iter().collect();
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, canonicalize(value)))
                    .collect(),
            )
        }
        Value::Array(entries) => Value::Array(entries.into_iter().map(canonicalize).collect()),
        other => other,
    }
}

#[derive(Default)]
struct Coordinator {
    locks: HashMap<(String, String), Weak<AsyncMutex<()>>>,
    incomplete: HashSet<(String, String)>,
}

static COORDINATOR: OnceLock<Mutex<Coordinator>> = OnceLock::new();

/// Serializes initialization of one physical name, not unrelated containers.
/// The caller must retain the guard through readiness, hooks and rollback.
pub(crate) async fn lock(target: &str, name: &str) -> Result<OwnedMutexGuard<()>, ReuseError> {
    let mutex = {
        let mut registry = COORDINATOR
            .get_or_init(|| Mutex::new(Coordinator::default()))
            .lock()
            .map_err(|_| ReuseError::CoordinatorPoisoned)?;
        registry.locks.retain(|_, lock| lock.strong_count() > 0);
        let key = (target.to_owned(), normalize_name(name).to_owned());
        if let Some(mutex) = registry.locks.get(&key).and_then(Weak::upgrade) {
            mutex
        } else {
            let mutex = Arc::new(AsyncMutex::new(()));
            registry.locks.insert(key, Arc::downgrade(&mutex));
            mutex
        }
    };
    Ok(mutex.lock_owned().await)
}

/// Records ownership of initialization until all startup hooks have succeeded.
pub(crate) fn mark_initializing(target: &str, id: &str) -> Result<(), ReuseError> {
    COORDINATOR
        .get_or_init(|| Mutex::new(Coordinator::default()))
        .lock()
        .map_err(|_| ReuseError::CoordinatorPoisoned)?
        .incomplete
        .insert((target.to_owned(), id.to_owned()));
    Ok(())
}

/// Clears a completed initialization, or one whose container was removed.
pub(crate) fn complete_startup(target: &str, id: &str) -> Result<(), ReuseError> {
    let Some(coordinator) = COORDINATOR.get() else {
        return Ok(());
    };
    coordinator
        .lock()
        .map_err(|_| ReuseError::CoordinatorPoisoned)?
        .incomplete
        .remove(&(target.to_owned(), id.to_owned()));
    Ok(())
}

/// Rejects a resource whose initialization failed earlier in this process.
pub(crate) fn ensure_initialized(target: &str, id: &str) -> Result<(), ReuseError> {
    let Some(coordinator) = COORDINATOR.get() else {
        return Ok(());
    };
    if coordinator
        .lock()
        .map_err(|_| ReuseError::CoordinatorPoisoned)?
        .incomplete
        .contains(&(target.to_owned(), id.to_owned()))
    {
        return Err(ReuseError::IncompleteStartup { id: id.to_owned() });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bollard::{
        models::{EndpointSettings, HostConfig, NetworkingConfig},
        query_parameters::CreateContainerOptionsBuilder,
    };

    use super::*;

    fn config() -> ContainerCreateBody {
        ContainerCreateBody {
            image: Some("redis:7.4.0".to_owned()),
            ..Default::default()
        }
    }

    fn identity(config: &ContainerCreateBody) -> ReuseIdentity {
        ReuseIdentity::new(config, None, &[], &[]).unwrap()
    }

    #[test]
    fn identity_ignores_map_order_and_framework_labels() {
        let mut first = config();
        first.labels = Some(HashMap::from([
            ("application".to_owned(), "fixture".to_owned()),
            ("purpose".to_owned(), "cache".to_owned()),
            ("org.testcontainers.session-id".to_owned(), "old".to_owned()),
        ]));
        let mut second = config();
        second.labels = Some(HashMap::from([
            ("purpose".to_owned(), "cache".to_owned()),
            ("org.testcontainers.session-id".to_owned(), "new".to_owned()),
            ("application".to_owned(), "fixture".to_owned()),
        ]));
        assert_eq!(
            identity(&first).fingerprint(),
            identity(&second).fingerprint()
        );
        second
            .labels
            .as_mut()
            .unwrap()
            .insert("purpose".to_owned(), "database".to_owned());
        assert_ne!(
            identity(&first).fingerprint(),
            identity(&second).fingerprint()
        );

        let mut framework_only = config();
        framework_only.labels = Some(HashMap::from([(
            "org.testcontainers.managed-by".to_owned(),
            "testcontainers".to_owned(),
        )]));
        assert_eq!(
            identity(&config()).fingerprint(),
            identity(&framework_only).fingerprint()
        );
    }

    #[test]
    fn environment_order_is_canonical_but_overrides_remain_significant() {
        let mut first = config();
        first.env = Some(vec![
            "A=old".to_owned(),
            "B=value=with=equals".to_owned(),
            "A=new".to_owned(),
        ]);
        let mut second = config();
        second.env = Some(vec!["A=new".to_owned(), "B=value=with=equals".to_owned()]);
        assert_eq!(
            identity(&first).fingerprint(),
            identity(&second).fingerprint()
        );
        second.env = Some(vec!["A=old".to_owned(), "B=value=with=equals".to_owned()]);
        assert_ne!(
            identity(&first).fingerprint(),
            identity(&second).fingerprint()
        );
    }

    #[test]
    fn custom_labels_under_testcontainers_prefix_affect_identity() {
        let mut first = config();
        first.labels = Some(HashMap::from([(
            "org.testcontainers.fixture-version".to_owned(),
            "one".to_owned(),
        )]));
        let mut second = first.clone();
        second.labels.as_mut().unwrap().insert(
            "org.testcontainers.fixture-version".to_owned(),
            "two".to_owned(),
        );
        assert_ne!(
            identity(&first).fingerprint(),
            identity(&second).fingerprint()
        );
    }

    #[test]
    fn effective_host_config_and_command_order_affect_identity() {
        let mut first = config();
        first.cmd = Some(vec!["first".to_owned(), "second".to_owned()]);
        let mut second = first.clone();
        second.cmd.as_mut().unwrap().reverse();
        assert_ne!(
            identity(&first).fingerprint(),
            identity(&second).fingerprint()
        );
        second = first.clone();
        second.host_config = Some(HostConfig {
            shm_size: Some(1024),
            ..Default::default()
        });
        assert_ne!(
            identity(&first).fingerprint(),
            identity(&second).fingerprint()
        );
    }

    #[test]
    fn secondary_networks_and_copied_contents_affect_identity() {
        let config = config();
        let first = [
            NetworkAttachment::new("primary"),
            NetworkAttachment::new("secondary").with_alias("one"),
        ];
        let second = [
            NetworkAttachment::new("primary"),
            NetworkAttachment::new("secondary").with_alias("two"),
        ];
        let first = ReuseIdentity::new(&config, None, &first, &[]).unwrap();
        let second = ReuseIdentity::new(&config, None, &second, &[]).unwrap();
        assert_ne!(first.fingerprint(), second.fingerprint());
        let copied =
            ReuseIdentity::new(&config, None, &[], &["payload-digest".to_owned()]).unwrap();
        assert_ne!(identity(&config).fingerprint(), copied.fingerprint());
    }

    #[test]
    fn network_alias_order_does_not_affect_identity() {
        let configured = |aliases: &[&str]| {
            let mut config = config();
            config.networking_config = Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    "primary".to_owned(),
                    EndpointSettings {
                        aliases: Some(aliases.iter().map(|alias| (*alias).to_owned()).collect()),
                        ..Default::default()
                    },
                )])),
            });
            config
        };
        let first = configured(&["second", "first"]);
        let second = configured(&["first", "second"]);
        let first_network = [NetworkAttachment::new("primary").with_aliases(["second", "first"])];
        let second_network = [NetworkAttachment::new("primary").with_aliases(["first", "second"])];
        assert_eq!(
            ReuseIdentity::new(&first, None, &first_network, &[])
                .unwrap()
                .fingerprint(),
            ReuseIdentity::new(&second, None, &second_network, &[])
                .unwrap()
                .fingerprint()
        );
    }

    #[test]
    fn platform_and_explicit_name_affect_identity() {
        let first = CreateContainerOptionsBuilder::new()
            .platform("linux/amd64")
            .name("first")
            .build();
        let second = CreateContainerOptionsBuilder::new()
            .platform("linux/arm64")
            .name("first")
            .build();
        let third = CreateContainerOptionsBuilder::new()
            .platform("linux/amd64")
            .name("second")
            .build();
        let fingerprint = ReuseIdentity::new(&config(), Some(&first), &[], &[]).unwrap();
        assert_ne!(
            fingerprint.fingerprint(),
            ReuseIdentity::new(&config(), Some(&second), &[], &[])
                .unwrap()
                .fingerprint()
        );
        assert_ne!(
            fingerprint.fingerprint(),
            ReuseIdentity::new(&config(), Some(&third), &[], &[])
                .unwrap()
                .fingerprint()
        );
    }

    #[test]
    fn generated_names_are_stable_and_session_scoped() {
        let identity = identity(&config());
        let first = identity.container_name(None, Some("first-session"));
        assert_eq!(first, identity.container_name(None, Some("first-session")));
        assert_ne!(first, identity.container_name(None, Some("second-session")));
        assert_ne!(first, identity.container_name(None, None));
        assert!(first.len() <= 63);
        assert_eq!(
            identity.container_name(Some("explicit"), Some("session")),
            "explicit"
        );
        assert_eq!(identity.container_name(Some("/explicit"), None), "explicit");
        assert_eq!(
            identity.container_name(Some(""), None),
            identity.container_name(None, None)
        );
    }

    #[test]
    fn optional_name_slash_does_not_change_identity() {
        let plain = CreateContainerOptionsBuilder::new().name("same").build();
        let prefixed = CreateContainerOptionsBuilder::new().name("/same").build();
        assert_eq!(
            ReuseIdentity::new(&config(), Some(&plain), &[], &[])
                .unwrap()
                .fingerprint(),
            ReuseIdentity::new(&config(), Some(&prefixed), &[], &[])
                .unwrap()
                .fingerprint()
        );
    }

    #[test]
    fn incomplete_initialization_is_scoped_and_cleared_after_completion() {
        let target = "startup-marker-test";
        let id = "incomplete-container";
        ensure_initialized(target, id).unwrap();
        mark_initializing(target, id).unwrap();
        assert!(matches!(
            ensure_initialized(target, id),
            Err(ReuseError::IncompleteStartup { id: actual }) if actual == id
        ));
        ensure_initialized("different-target", id).unwrap();
        ensure_initialized(target, "different-container").unwrap();
        complete_startup(target, id).unwrap();
        ensure_initialized(target, id).unwrap();
        complete_startup(target, id).unwrap();
    }

    #[tokio::test]
    async fn coordinator_serializes_equivalent_names_without_blocking_others() {
        let first = lock("coordinator-test", "first").await.unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (completed, mut finished) = tokio::sync::oneshot::channel();
        let waiting = tokio::spawn(async move {
            started.send(()).unwrap();
            let _guard = lock("coordinator-test", "/first").await.unwrap();
            completed.send(()).unwrap();
        });
        ready.await.unwrap();
        assert!(finished.try_recv().is_err());
        let independent = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lock("coordinator-test", "second"),
        )
        .await
        .unwrap()
        .unwrap();
        drop(independent);
        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(5), finished)
            .await
            .unwrap()
            .unwrap();
        waiting.await.unwrap();
    }
}
