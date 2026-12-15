use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::{normalize_name, ReuseError};

#[derive(Default)]
struct Registry {
    locks: HashMap<(String, String), Weak<AsyncMutex<()>>>,
    incomplete: HashSet<(String, String)>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

/// Coordinates startup and remembers unfinished initialization for one Docker target.
/// All instances share process-local state; they do not coordinate separate processes.
#[derive(Clone)]
pub(crate) struct ReuseCoordinator {
    target: String,
    registry: &'static Mutex<Registry>,
}

impl ReuseCoordinator {
    pub(crate) fn new(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            registry: REGISTRY.get_or_init(|| Mutex::new(Registry::default())),
        }
    }

    /// Retain the returned guard through readiness, hooks and rollback.
    pub(crate) async fn lock(&self, name: &str) -> Result<OwnedMutexGuard<()>, ReuseError> {
        let mutex = {
            let mut registry = self.registry()?;
            registry.locks.retain(|_, lock| lock.strong_count() > 0);
            let key = (self.target.clone(), normalize_name(name).to_owned());
            match registry.locks.get(&key).and_then(Weak::upgrade) {
                Some(mutex) => mutex,
                None => {
                    let mutex = Arc::new(AsyncMutex::new(()));
                    registry.locks.insert(key, Arc::downgrade(&mutex));
                    mutex
                }
            }
        };
        Ok(mutex.lock_owned().await)
    }

    pub(crate) fn begin_initialization(&self, id: &str) -> Result<(), ReuseError> {
        self.registry()?
            .incomplete
            .insert((self.target.clone(), id.to_owned()));
        Ok(())
    }

    /// Clear the marker after successful startup or confirmed container removal.
    pub(crate) fn clear_initialization(&self, id: &str) -> Result<(), ReuseError> {
        self.registry()?
            .incomplete
            .remove(&(self.target.clone(), id.to_owned()));
        Ok(())
    }

    pub(crate) fn ensure_initialized(&self, id: &str) -> Result<(), ReuseError> {
        if self
            .registry()?
            .incomplete
            .contains(&(self.target.clone(), id.to_owned()))
        {
            return Err(ReuseError::IncompleteStartup { id: id.to_owned() });
        }
        Ok(())
    }

    fn registry(&self) -> Result<MutexGuard<'_, Registry>, ReuseError> {
        self.registry
            .lock()
            .map_err(|_| ReuseError::CoordinatorPoisoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_initialization_is_scoped_and_cleared_after_completion() {
        let coordinator = ReuseCoordinator::new("startup-marker-test".to_owned());
        let id = "incomplete-container";
        coordinator.ensure_initialized(id).unwrap();
        coordinator.begin_initialization(id).unwrap();
        assert!(matches!(
            coordinator.ensure_initialized(id),
            Err(ReuseError::IncompleteStartup { id: actual }) if actual == id
        ));
        ReuseCoordinator::new("different-target".to_owned())
            .ensure_initialized(id)
            .unwrap();
        coordinator
            .ensure_initialized("different-container")
            .unwrap();
        coordinator.clear_initialization(id).unwrap();
        coordinator.ensure_initialized(id).unwrap();
        coordinator.clear_initialization(id).unwrap();
    }

    #[tokio::test]
    async fn coordinator_serializes_equivalent_names_without_blocking_others() {
        let coordinator = ReuseCoordinator::new("coordinator-test".to_owned());
        let first = coordinator.lock("first").await.unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (completed, mut finished) = tokio::sync::oneshot::channel();
        let waiting = tokio::spawn(async move {
            started.send(()).unwrap();
            let _guard = ReuseCoordinator::new("coordinator-test".to_owned())
                .lock("/first")
                .await
                .unwrap();
            completed.send(()).unwrap();
        });
        ready.await.unwrap();
        assert!(finished.try_recv().is_err());
        let independent = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            coordinator.lock("second"),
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
