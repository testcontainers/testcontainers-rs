//! Optional signal-time tracking. The normal runner owns resources without it.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use tokio::sync::Notify;

use crate::core::{
    cleanup::{CleanupPolicy, ContainerKey, ContainerResource},
    error::{Result, TestcontainersError},
};

#[derive(Clone, Copy)]
enum Startup {
    Starting,
    Ready,
}

struct Entry {
    resource: Arc<ContainerResource>,
    startup: Startup,
    active_removals: usize,
}

impl Entry {
    fn eligible(&self) -> bool {
        self.active_removals > 0
            || !self.resource.container_present()
            || match self.startup {
                Startup::Starting => self.resource.policy().remove_on_failed_start(),
                Startup::Ready => self.resource.policy().remove_on_interrupt(),
            }
    }
}

#[derive(Default, Clone, Copy)]
enum Phase {
    #[default]
    Open,
    Closing,
    Finished,
}

#[derive(Default)]
struct Registry {
    phase: Phase,
    admitted: usize,
    entries: HashMap<ContainerKey, Entry>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
static CHANGED: Notify = Notify::const_new();

impl Registry {
    fn lock() -> std::sync::MutexGuard<'static, Self> {
        REGISTRY
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn ensure_open(&self) -> Result<()> {
        match self.phase {
            Phase::Open => Ok(()),
            Phase::Closing | Phase::Finished => Err(TestcontainersError::other(StartupInterrupted)),
        }
    }

    fn request_removal(&mut self, key: &ContainerKey) -> bool {
        if matches!(self.phase, Phase::Finished) {
            return false;
        }
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        entry.active_removals += 1;
        true
    }

    fn finish_if_idle(&mut self) -> bool {
        match self.phase {
            Phase::Open => false,
            Phase::Closing => {
                if self.admitted != 0 || self.entries.values().any(Entry::eligible) {
                    return false;
                }
                self.phase = Phase::Finished;
                true
            }
            Phase::Finished => true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("container startup interrupted by process cleanup")]
struct StartupInterrupted;

/// Covers preparation, creation and rollback. An admitted create may return its
/// ID after shutdown starts; it is registered before this ticket is released.
pub(crate) struct Admission;

impl Drop for Admission {
    fn drop(&mut self) {
        Registry::lock().admitted -= 1;
        changed();
    }
}

pub(crate) fn admit(policy: CleanupPolicy) -> Result<Option<Admission>> {
    if !policy.remove_on_failed_start() {
        return Ok(None);
    }
    super::ensure_started();
    let mut registry = Registry::lock();
    registry.ensure_open()?;
    registry.admitted += 1;
    Ok(Some(Admission))
}

pub(crate) fn register(resource: Arc<ContainerResource>, ready: bool) {
    if !resource.policy().remove_on_failed_start() {
        return;
    }
    super::ensure_started();
    let startup = if ready {
        Startup::Ready
    } else {
        Startup::Starting
    };
    let previous = {
        let mut registry = Registry::lock();
        let active_removals = registry
            .entries
            .get(resource.key())
            .map_or(0, |entry| entry.active_removals);
        registry.entries.insert(
            resource.key().clone(),
            Entry {
                resource,
                startup,
                active_removals,
            },
        )
    };
    drop(previous);
    changed();
}

pub(crate) fn check_startup() -> Result<()> {
    Registry::lock().ensure_open()
}

pub(crate) fn commit(resource: &ContainerResource) -> Result<()> {
    if !resource.policy().remove_on_failed_start() {
        return Ok(());
    }
    let mut registry = Registry::lock();
    registry.ensure_open()?;
    let entry = registry
        .entries
        .get_mut(resource.key())
        .ok_or_else(|| TestcontainersError::other(StartupInterrupted))?;
    entry.startup = Startup::Ready;
    Ok(())
}

/// Keeps one accepted removal eligible until its owned task finishes.
pub(crate) struct RemovalRequest(ContainerKey);

impl Drop for RemovalRequest {
    fn drop(&mut self) {
        if let Some(entry) = Registry::lock().entries.get_mut(&self.0) {
            entry.active_removals -= 1;
        }
        changed();
    }
}

/// The handoff and shutdown's final idle check use the same lock.
pub(crate) fn request_removal(resource: &ContainerResource) -> Option<RemovalRequest> {
    let mut registry = Registry::lock();
    if !registry.request_removal(resource.key()) {
        return None;
    }
    drop(registry);
    changed();
    Some(RemovalRequest(resource.key().clone()))
}

pub(super) fn eligible(key: &ContainerKey) -> bool {
    Registry::lock()
        .entries
        .get(key)
        .is_some_and(Entry::eligible)
}

pub(super) fn finish_if_idle() -> bool {
    Registry::lock().finish_if_idle()
}

pub(crate) fn unregister(key: &ContainerKey) {
    // Resource metadata has no I/O in Drop; leases have already settled.
    let removed = Registry::lock().entries.remove(key);
    drop(removed);
    changed();
}

pub(crate) fn close() {
    let mut registry = Registry::lock();
    if matches!(registry.phase, Phase::Open) {
        registry.phase = Phase::Closing;
    }
    drop(registry);
    changed();
}

pub(super) fn snapshot() -> (Vec<Arc<ContainerResource>>, usize) {
    let registry = Registry::lock();
    let resources = registry
        .entries
        .values()
        .filter(|entry| entry.eligible())
        .map(|entry| entry.resource.clone())
        .collect();
    (resources, registry.admitted)
}

pub(crate) fn changed() {
    CHANGED.notify_one();
}

pub(super) async fn wait_for_change() {
    tokio::select! {
        () = CHANGED.notified() => {},
        () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {},
    }
}

#[cfg(all(test, feature = "reusable-containers"))]
mod tests {
    use super::*;
    use crate::test_support::{Response, TestDocker};

    #[tokio::test]
    async fn final_idle_check_orders_with_removal_handoffs() {
        let docker = TestDocker::new(|_| async { Response::new(204, "") }).await;
        let resource = ContainerResource::new(
            "handoff".into(),
            docker.client.clone(),
            CleanupPolicy::Persistent,
            vec![],
        );
        let key = resource.key().clone();
        let mut registry = Registry {
            phase: Phase::Closing,
            ..Default::default()
        };
        registry.entries.insert(
            key.clone(),
            Entry {
                resource,
                startup: Startup::Ready,
                active_removals: 0,
            },
        );
        // A stale empty snapshot cannot finish after a removal was accepted.
        assert!(!registry.entries.values().any(Entry::eligible));
        assert!(registry.request_removal(&key));
        assert!(!registry.finish_if_idle());
        registry.entries.get_mut(&key).unwrap().active_removals -= 1;
        assert!(registry.finish_if_idle());
        // Conversely, finishing first closes the handoff to subsequent callers.
        assert!(!registry.request_removal(&key));
        assert!(!registry.entries.values().any(Entry::eligible));
    }
}
