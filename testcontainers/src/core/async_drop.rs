use std::{io, sync::OnceLock};

use futures::future::BoxFuture;
use tokio::runtime::{Handle, Runtime, RuntimeFlavor};

static BACKGROUND_WORKER: OnceLock<Result<BackgroundWorker, io::Error>> = OnceLock::new();

struct BackgroundWorker {
    runtime: Runtime,
    drop_sender: tokio::sync::mpsc::UnboundedSender<BoxFuture<'static, ()>>,
}

impl BackgroundWorker {
    fn shared() -> Result<&'static Self, io::Error> {
        BACKGROUND_WORKER
            .get_or_init(|| {
                // Consumers may themselves drop containers. A multi-thread runtime
                // lets async_drop use block_in_place without blocking this worker.
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .thread_name("testcontainers-background")
                    .enable_all()
                    .build()?;
                let (drop_sender, mut drop_receiver) =
                    tokio::sync::mpsc::unbounded_channel::<BoxFuture<'static, ()>>();
                runtime.spawn(async move {
                    while let Some(future) = drop_receiver.recv().await {
                        future.await;
                    }
                });
                Ok(Self {
                    runtime,
                    drop_sender,
                })
            })
            .as_ref()
            .map_err(|error| io::Error::new(error.kind(), error.to_string()))
    }
}

/// Returns an executor that can keep polling tasks while async_drop waits for them.
/// Multi-thread callers retain their executor; current-thread callers share the
/// background worker used for container cleanup.
pub(crate) fn task_handle() -> Result<Handle, io::Error> {
    let handle = Handle::current();
    match handle.runtime_flavor() {
        RuntimeFlavor::CurrentThread => Ok(BackgroundWorker::shared()?.runtime.handle().clone()),
        RuntimeFlavor::MultiThread => Ok(handle),
        _ => unreachable!("unsupported runtime flavor"),
    }
}

/// A helper to perform async operations in `Drop` implementation.
///
/// The behavior depends on the runtime flavor used in the test:
/// - `multi-threaded` runtime: it will use `tokio::task::block_in_place` to run the provided future
/// - `current-thread` runtime: it sends the future to the shared background worker.
///   Cleanup futures are processed sequentially, alongside independently spawned tasks.
// We can consider creating `AsyncDrop` trait + `AsyncDropGuard<T: AsyncDrop>` wrapper to make it more ergonomic.
// However, we have a only couple of places where we need this functionality.
pub(crate) fn async_drop(future: impl std::future::Future<Output = ()> + Send + 'static) {
    let handle = tokio::runtime::Handle::current();
    match handle.runtime_flavor() {
        tokio::runtime::RuntimeFlavor::CurrentThread => {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            BackgroundWorker::shared()
                .expect("failed to initialize background worker")
                .drop_sender
                .send(Box::pin(async move {
                    future.await;
                    let _ = tx.send(());
                }))
                .expect("drop-worker must be running: failed to send drop task");
            let _ = rx.recv();
        }
        tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(move || handle.block_on(future))
        }
        _ => unreachable!("unsupported runtime flavor"),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::{async_drop, task_handle};

    #[test]
    fn background_tasks_can_perform_async_drop() {
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let task = task_handle().unwrap().spawn(async {
                    async_drop(async {
                        // Cleanup must be able to yield while its caller waits.
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    });
                });
                task.await.unwrap();
            });
            sender.send(()).unwrap();
        });
        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("background tasks must not deadlock when dropping containers");
    }
}
