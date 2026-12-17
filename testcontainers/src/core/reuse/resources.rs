//! Process-local ownership of reusable containers, separate from cleanup execution.
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
};

use super::normalize_name;
use crate::core::{
    cleanup::{ContainerKey, ContainerResource},
    client::Client,
};

#[derive(Default)]
struct Registry {
    resources: HashMap<ContainerKey, (String, Arc<ContainerResource>)>,
    names: HashMap<(String, String), HashSet<String>>,
}

static RESOURCES: OnceLock<Mutex<Registry>> = OnceLock::new();

/// Retains resource ownership independently of the handles returned to callers.
/// Name lookup is scoped to the connected Docker endpoint. A name can have more
/// than one retained ID if an external client renamed an earlier container.
pub(crate) struct ReusableResources;

impl ReusableResources {
    fn registry() -> std::sync::MutexGuard<'static, Registry> {
        RESOURCES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn retain(name: &str, resource: Arc<ContainerResource>) {
        let key = resource.key().clone();
        let name = normalize_name(name).to_owned();
        let previous = {
            let mut registry = Self::registry();
            registry
                .names
                .entry((key.docker_host.clone(), name.clone()))
                .or_default()
                .insert(key.id.clone());
            registry.resources.insert(key, (name, resource))
        };
        drop(previous);
    }

    pub(crate) fn get(client: &Client, id: &str) -> Option<Arc<ContainerResource>> {
        Self::registry()
            .resources
            .get(&ContainerKey {
                docker_host: client.endpoint().to_owned(),
                id: id.to_owned(),
            })
            .map(|(_, resource)| resource.clone())
    }

    pub(crate) fn forget(resource: &ContainerResource) {
        let removed = {
            let mut registry = Self::registry();
            let removed = registry.resources.remove(resource.key());
            if let Some((name, _)) = &removed {
                let name_key = (resource.key().docker_host.clone(), name.clone());
                if let Some(ids) = registry.names.get_mut(&name_key) {
                    ids.remove(resource.id());
                    if ids.is_empty() {
                        registry.names.remove(&name_key);
                    }
                }
            }
            removed
        };
        drop(removed);
    }

    /// Called while the request's existing name lock is held. Missing names do
    /// not prove old IDs absent: Docker users may have renamed those containers.
    pub(crate) async fn reconcile(client: &Client, name: &str) {
        Self::reconcile_except(client, name, None).await
    }

    /// Explicit removal can reclaim historical siblings without putting their
    /// uncertain inspection or network cleanup on successful acquisition's path.
    pub(crate) async fn reconcile_siblings(resource: &ContainerResource) {
        let name = Self::registry()
            .resources
            .get(resource.key())
            .map(|(name, _)| name.clone());
        if let Some(name) = name {
            Self::reconcile_except(resource.client(), &name, Some(resource.id())).await;
        }
    }

    async fn reconcile_except(client: &Client, name: &str, excluded: Option<&str>) {
        let resources: Vec<_> = {
            let registry = Self::registry();
            let name_key = (
                client.endpoint().to_owned(),
                normalize_name(name).to_owned(),
            );
            registry
                .names
                .get(&name_key)
                .into_iter()
                .flatten()
                .filter(|id| Some(id.as_str()) != excluded)
                .filter_map(|id| {
                    registry.resources.get(&ContainerKey {
                        docker_host: name_key.0.clone(),
                        id: id.clone(),
                    })
                })
                .map(|(_, resource)| resource.clone())
                .collect()
        };
        for resource in resources {
            let absent = if resource.container_present() {
                match client.inspect_optional(resource.id()).await {
                    Ok(container) => container.is_none(),
                    Err(error) => {
                        log::warn!(
                            "Could not reconcile reusable container {}: {error}",
                            resource.id()
                        );
                        continue;
                    }
                }
            } else {
                true
            };
            if absent {
                // Absence is already established. A network failure must not pin
                // the absent container or stop creation of its replacement.
                if let Err(error) = resource.confirm_removed().await {
                    log::error!(
                        "Failed to release networks of absent reusable container {}: {error}",
                        resource.id()
                    );
                }
                Self::forget(&resource);
                #[cfg(feature = "watchdog")]
                if resource.ownership_released() {
                    crate::watchdog::unregister(resource.key());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::cleanup::CleanupPolicy,
        test_support::{Response, TestDocker},
    };

    #[tokio::test]
    async fn unconfirmed_absence_keeps_retained_ownership() {
        for status in [200, 500] {
            let docker = TestDocker::new(move |request| async move {
                assert!(request.path.contains("/containers/renamed-id/json"));
                Response::new(status, r#"{"Id":"renamed-id","message":"inspect failure"}"#)
            })
            .await;
            let resource = ContainerResource::new(
                "renamed-id".to_owned(),
                docker.client.clone(),
                CleanupPolicy::Persistent,
                Vec::new(),
            );
            ReusableResources::retain("original-name", resource.clone());
            ReusableResources::reconcile(&docker.client, "original-name").await;
            assert!(Arc::ptr_eq(
                &ReusableResources::get(&docker.client, resource.id()).unwrap(),
                &resource
            ));
            assert!(resource.container_present());
            ReusableResources::forget(&resource);
        }
    }

    #[tokio::test]
    async fn sibling_reconciliation_releases_only_absent_historical_ids() {
        let docker = TestDocker::new(|request| async move {
            assert!(request.path.contains("/containers/old-id/json"));
            Response::new(404, r#"{"message":"No such container"}"#)
        })
        .await;
        let old = ContainerResource::new(
            "old-id".into(),
            docker.client.clone(),
            CleanupPolicy::Persistent,
            Vec::new(),
        );
        let current = ContainerResource::new(
            "current-id".into(),
            docker.client.clone(),
            CleanupPolicy::Persistent,
            Vec::new(),
        );
        ReusableResources::retain("same-name", old.clone());
        ReusableResources::retain("same-name", current.clone());
        ReusableResources::reconcile_siblings(&current).await;
        assert!(!old.container_present());
        assert!(ReusableResources::get(&docker.client, old.id()).is_none());
        assert!(current.container_present());
        assert!(ReusableResources::get(&docker.client, current.id()).is_some());
        ReusableResources::forget(&current);
    }
}
