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
    resources: HashMap<ContainerKey, Retained>,
    names: HashMap<(String, String), HashSet<String>>,
}

struct Retained {
    name: String,
    resource: Arc<ContainerResource>,
    reconciling: bool,
}

/// Reset this resource's scheduling flag even if its owned job is cancelled.
struct Reconciliation {
    resource: Arc<ContainerResource>,
}

impl Reconciliation {
    async fn run(self) {
        let resource = &self.resource;
        let absent = if resource.container_present() {
            match resource.client().inspect_optional(resource.id()).await {
                Ok(container) => container.is_none(),
                Err(error) => {
                    log::warn!(
                        "Could not reconcile reusable container {}: {error}",
                        resource.id()
                    );
                    return;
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
            ReusableResources::forget(resource);
            #[cfg(feature = "watchdog")]
            if resource.ownership_released() {
                crate::watchdog::unregister(resource.key());
            }
        }
    }
}

impl Drop for Reconciliation {
    fn drop(&mut self) {
        let mut registry = ReusableResources::registry();
        if let Some(entry) = registry.resources.get_mut(self.resource.key()) {
            if Arc::ptr_eq(&entry.resource, &self.resource) {
                entry.reconciling = false;
            }
        }
    }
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
            registry.resources.insert(
                key,
                Retained {
                    name,
                    resource,
                    reconciling: false,
                },
            )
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
            .map(|entry| entry.resource.clone())
    }

    pub(crate) fn forget(resource: &ContainerResource) {
        let removed = {
            let mut registry = Self::registry();
            let removed = registry.resources.remove(resource.key());
            if let Some(entry) = &removed {
                let name_key = (resource.key().docker_host.clone(), entry.name.clone());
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

    /// Schedule work on the caller's runtime; historical cleanup never delays
    /// acquisition or explicit removal of the requested Docker container.
    #[cfg(test)]
    fn reconcile(client: &Client, name: &str) {
        Self::schedule(client, name, None);
    }

    pub(crate) fn reconcile_siblings(resource: &ContainerResource) {
        let name = Self::registry()
            .resources
            .get(resource.key())
            .map(|entry| entry.name.clone());
        if let Some(name) = name {
            Self::schedule(resource.client(), &name, Some(resource.id()));
        }
    }

    fn schedule(client: &Client, name: &str, excluded: Option<&str>) {
        let reconciliations = {
            let mut registry = Self::registry();
            let name_key = (
                client.endpoint().to_owned(),
                normalize_name(name).to_owned(),
            );
            let ids: Vec<_> = registry
                .names
                .get(&name_key)
                .into_iter()
                .flatten()
                .filter(|id| Some(id.as_str()) != excluded)
                .cloned()
                .collect();
            ids.into_iter()
                .filter_map(|id| {
                    let entry = registry.resources.get_mut(&ContainerKey {
                        docker_host: name_key.0.clone(),
                        id,
                    })?;
                    if entry.reconciling {
                        return None;
                    }
                    entry.reconciling = true;
                    Some(Reconciliation {
                        resource: entry.resource.clone(),
                    })
                })
                .collect::<Vec<_>>()
        };
        for reconciliation in reconciliations {
            tokio::spawn(reconciliation.run());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{cleanup::CleanupPolicy, network::NetworkLease},
        test_support::{Response, TestDocker},
    };

    async fn wait_for_reconciliation(resource: &ContainerResource) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let active = ReusableResources::registry()
                    .resources
                    .get(resource.key())
                    .is_some_and(|entry| entry.reconciling);
                if !active {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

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
            ReusableResources::reconcile(&docker.client, "original-name");
            wait_for_reconciliation(&resource).await;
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
        ReusableResources::reconcile_siblings(&current);
        wait_for_reconciliation(&old).await;
        assert!(!old.container_present());
        assert!(ReusableResources::get(&docker.client, old.id()).is_none());
        assert!(current.container_present());
        assert!(ReusableResources::get(&docker.client, current.id()).is_some());
        ReusableResources::forget(&current);
    }

    #[tokio::test]
    async fn overlapping_reconciliation_does_not_duplicate_in_flight_work() {
        let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let docker = TestDocker::new({
            let release = release.clone();
            move |_| {
                let sent = sent.clone();
                let release = release.clone();
                async move {
                    sent.send(()).unwrap();
                    release.acquire().await.unwrap().forget();
                    Response::new(200, r#"{"Id":"busy-id"}"#)
                }
            }
        })
        .await;
        let resource = ContainerResource::new(
            "busy-id".into(),
            docker.client.clone(),
            CleanupPolicy::Persistent,
            Vec::new(),
        );
        ReusableResources::retain("busy-name", resource.clone());
        ReusableResources::reconcile(&docker.client, "busy-name");
        tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        ReusableResources::reconcile(&docker.client, "busy-name");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), requests.recv())
                .await
                .is_err()
        );
        release.add_permits(1);
        wait_for_reconciliation(&resource).await;
        ReusableResources::reconcile(&docker.client, "busy-name");
        tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        release.add_permits(1);
        wait_for_reconciliation(&resource).await;
        ReusableResources::forget(&resource);
    }

    #[tokio::test]
    async fn stalled_reconciliation_does_not_delay_another_resource() {
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        let inspections = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let (blocked, mut blocked_requests) = tokio::sync::mpsc::unbounded_channel();
        let (deleted, mut deleted_networks) = tokio::sync::mpsc::unbounded_channel();
        let docker = TestDocker::new({
            let inspections = inspections.clone();
            let release = release.clone();
            move |request| {
                let inspections = inspections.clone();
                let release = release.clone();
                let blocked = blocked.clone();
                let deleted = deleted.clone();
                async move {
                    if request.path.ends_with("/networks") {
                        return Response::new(200, "[]");
                    }
                    if request.path.ends_with("/networks/create") {
                        let body: serde_json::Value =
                            serde_json::from_slice(&request.body).unwrap();
                        return Response::new(
                            201,
                            serde_json::json!({"Id": body["Name"], "Warning": ""}).to_string(),
                        );
                    }
                    if request.path.contains("/containers/") {
                        if inspections.fetch_add(1, Ordering::SeqCst) == 0 {
                            blocked.send(request.path).unwrap();
                            release.acquire().await.unwrap().forget();
                        }
                        return Response::new(404, r#"{"message":"No such container"}"#);
                    }
                    assert_eq!(request.method, "DELETE");
                    deleted
                        .send(request.path.rsplit('/').next().unwrap().to_owned())
                        .unwrap();
                    Response::new(204, "")
                }
            }
        })
        .await;
        let mut resources = Vec::new();
        for (id, network) in [("old-a", "network-a"), ("old-b", "network-b")] {
            let lease = NetworkLease::acquire(network, docker.client.clone())
                .await
                .unwrap()
                .unwrap();
            let resource = ContainerResource::new(
                id.to_owned(),
                docker.client.clone(),
                CleanupPolicy::Persistent,
                vec![Arc::new(lease)],
            );
            ReusableResources::retain("same-name", resource.clone());
            resources.push(resource);
        }
        ReusableResources::reconcile(&docker.client, "same-name");
        let blocked = tokio::time::timeout(Duration::from_secs(5), blocked_requests.recv())
            .await
            .unwrap()
            .unwrap();
        let (other, expected_network) = if blocked.contains("/old-a/") {
            (&resources[1], "network-b")
        } else {
            (&resources[0], "network-a")
        };
        let reclaimed = tokio::time::timeout(Duration::from_secs(5), async {
            let network = deleted_networks.recv().await;
            wait_for_reconciliation(other).await;
            network
        })
        .await;
        // Always release the stalled request before asserting the independent result.
        release.add_permits(1);
        for resource in &resources {
            wait_for_reconciliation(resource).await;
        }
        assert_eq!(
            reclaimed.expect("a stalled historical ID must not delay another network"),
            Some(expected_network.to_owned())
        );
        for resource in &resources {
            assert!(!resource.container_present());
            assert!(ReusableResources::get(&docker.client, resource.id()).is_none());
        }
        assert_eq!(inspections.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn explicit_rm_does_not_wait_for_historical_inspection() {
        let inspecting = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let deleting = Arc::new(tokio::sync::Notify::new());
        let docker = TestDocker::new({
            let (inspecting, release, deleting) =
                (inspecting.clone(), release.clone(), deleting.clone());
            move |request| {
                let (inspecting, release, deleting) =
                    (inspecting.clone(), release.clone(), deleting.clone());
                async move {
                    if request.path.contains("/containers/old-id/json") {
                        inspecting.notify_one();
                        release.notified().await;
                        return Response::new(200, r#"{"Id":"old-id"}"#);
                    }
                    assert!(request.path.contains("/containers/current-id?"));
                    assert_eq!(request.method, "DELETE");
                    deleting.notify_one();
                    Response::new(204, "")
                }
            }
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
        let container = crate::ContainerAsync::construct(
            current,
            crate::GenericImage::new("unused", "tag").into(),
            #[cfg(feature = "host-port-exposure")]
            None,
        );
        let removal = tokio::spawn(container.rm());
        let historical =
            tokio::time::timeout(std::time::Duration::from_secs(5), inspecting.notified()).await;
        let deleted =
            tokio::time::timeout(std::time::Duration::from_secs(1), deleting.notified()).await;
        // Always unblock history before assertions, including on regression.
        release.notify_one();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), removal).await;
        wait_for_reconciliation(&old).await;
        ReusableResources::forget(&old);
        historical.expect("historical inspection must have started");
        deleted.expect("current DELETE must proceed while historical inspection is pending");
        result.unwrap().unwrap().unwrap();
    }
}
