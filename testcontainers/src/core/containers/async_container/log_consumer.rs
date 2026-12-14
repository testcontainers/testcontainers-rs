use std::{
    io,
    sync::{Arc, OnceLock},
    time::Duration,
};

use tokio::{runtime::Runtime, task::JoinHandle};
use tokio_stream::StreamExt;

use crate::core::{client::Client, logs::consumer::LogConsumer};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
static LOG_RUNTIME: OnceLock<Result<Runtime, io::Error>> = OnceLock::new();

/// Runs independently of the caller's runtime, which can be blocked by Drop.
pub(super) struct LogConsumerTask {
    handle: JoinHandle<()>,
}

impl LogConsumerTask {
    pub(super) fn start(
        client: Arc<Client>,
        id: String,
        consumers: Vec<Box<dyn LogConsumer>>,
    ) -> Result<Self, io::Error> {
        let runtime = LOG_RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("testcontainers-logs")
                .enable_all()
                .build()
        });
        let runtime = runtime
            .as_ref()
            .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
        let handle = runtime.spawn(async move {
            let mut logs = client.logs(&id, true);
            while let Some(result) = logs.next().await {
                match result {
                    Ok(record) => {
                        for consumer in &consumers {
                            consumer.accept(&record).await;
                            tokio::task::yield_now().await;
                        }
                    }
                    Err(error) => {
                        log::warn!("Failed to read log frame for container {id}: {error}");
                    }
                }
            }
        });
        Ok(Self { handle })
    }

    pub(super) async fn drain(mut self) {
        match tokio::time::timeout(DRAIN_TIMEOUT, &mut self.handle).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log::warn!("Log consumer task failed: {error}"),
            Err(_) => log::warn!("Timed out draining container log consumers"),
        }
    }
}

impl Drop for LogConsumerTask {
    fn drop(&mut self) {
        // Covers drain timeouts, cancelled removal, keep mode and reusable handles.
        self.handle.abort();
    }
}
