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
    removal_requested: bool,
}

#[derive(Default)]
struct Registry {
    closing: bool,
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
        if self.closing {
            return Err(TestcontainersError::other(StartupInterrupted));
        }
        Ok(())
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
        let removal_requested = registry
            .entries
            .get(resource.key())
            .is_some_and(|entry| entry.removal_requested);
        registry.entries.insert(
            resource.key().clone(),
            Entry {
                resource,
                startup,
                removal_requested,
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

/// Record accepted explicit removal before its asynchronous task is spawned.
pub(crate) fn request_removal(resource: &ContainerResource) {
    if let Some(entry) = Registry::lock().entries.get_mut(resource.key()) {
        entry.removal_requested = true;
    }
    changed();
}

pub(crate) fn unregister(key: &ContainerKey) {
    // Resource metadata has no I/O in Drop; leases have already settled.
    let removed = Registry::lock().entries.remove(key);
    drop(removed);
    changed();
}

pub(crate) fn close() {
    Registry::lock().closing = true;
    changed();
}

pub(super) fn snapshot() -> (Vec<Arc<ContainerResource>>, usize) {
    let registry = Registry::lock();
    let resources = registry
        .entries
        .values()
        .filter(|entry| {
            entry.removal_requested
                || match entry.startup {
                    Startup::Starting => entry.resource.policy().remove_on_failed_start(),
                    Startup::Ready => entry.resource.policy().remove_on_interrupt(),
                }
        })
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
