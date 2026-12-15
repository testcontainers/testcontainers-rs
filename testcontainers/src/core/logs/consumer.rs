use futures::{future::BoxFuture, FutureExt};

use crate::core::logs::LogFrame;

pub mod logging_consumer;

/// Log consumer is a trait that allows to consume log frames.
/// Consumers are called for each log frame on the caller's multi-thread Tokio
/// runtime, or on a shared background worker for current-thread callers. Their
/// futures must not block the executor or depend on progress of the test's task
/// during container destruction.
///
/// Explicit removal waits up to five seconds for pending log delivery, as does
/// dropping a container that will be removed. Dropping a kept or reusable handle
/// cancels log delivery without stopping the container. Consumers that fail or
/// exceed the draining limit are cancelled so container removal can continue.
pub trait LogConsumer: Send + Sync {
    fn accept<'a>(&'a self, record: &'a LogFrame) -> BoxFuture<'a, ()>;
}

impl<F> LogConsumer for F
where
    F: Fn(&LogFrame) + Send + Sync,
{
    fn accept<'a>(&'a self, record: &'a LogFrame) -> BoxFuture<'a, ()> {
        // preferably to spawn blocking task
        async move {
            self(record);
        }
        .boxed()
    }
}
