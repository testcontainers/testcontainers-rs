use futures::{future::BoxFuture, FutureExt};

use crate::core::logs::LogFrame;

pub mod logging_consumer;

/// Log consumer is a trait that allows to consume log frames.
/// Consumers are called for each log frame on a shared background runtime. Their
/// futures must not block that runtime or depend on progress of the test's runtime
/// during container destruction.
///
/// Removing or dropping a non-reusable container waits up to five seconds for
/// pending log delivery. Consumers that fail or exceed that limit are cancelled
/// so container removal can continue.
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
