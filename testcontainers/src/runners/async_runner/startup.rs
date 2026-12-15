use std::{future::Future, time::Duration};

use tokio::time::{timeout_at, Instant};

use crate::core::error::WaitContainerError;

/// One startup budget shared by all initialization stages.
#[derive(Clone, Copy)]
pub(super) struct StartupDeadline {
    at: Option<Instant>,
}

impl StartupDeadline {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            // As with Tokio's timeout, an unrepresentable deadline must not panic.
            at: Instant::now().checked_add(timeout),
        }
    }

    pub(super) async fn run<F: Future>(&self, future: F) -> Result<F::Output, WaitContainerError> {
        match self.at {
            Some(at) => timeout_at(at, future)
                .await
                .map_err(|_| WaitContainerError::StartupTimeout),
            None => Ok(future.await),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unrepresentable_duration_does_not_panic() {
        let deadline = StartupDeadline::new(Duration::MAX);
        assert_eq!(deadline.run(async { 42 }).await.unwrap(), 42);
    }

    #[tokio::test]
    async fn an_expired_budget_is_not_reset_for_the_next_stage() {
        let deadline = StartupDeadline {
            at: Some(Instant::now() - Duration::from_secs(1)),
        };
        assert!(matches!(
            deadline.run(std::future::pending::<()>()).await,
            Err(WaitContainerError::StartupTimeout)
        ));
    }
}
