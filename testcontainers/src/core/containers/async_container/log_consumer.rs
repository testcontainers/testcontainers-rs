use std::{sync::Arc, time::Duration};

use tokio::{runtime::Handle, task::JoinHandle};
use tokio_stream::StreamExt;

use crate::core::{client::Client, logs::consumer::LogConsumer};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Owns the log follower and bounds how long cleanup waits for its consumers.
pub(super) struct LogConsumerTask {
    handle: JoinHandle<()>,
}

impl LogConsumerTask {
    pub(super) fn start(
        runtime: &Handle,
        client: Arc<Client>,
        id: String,
        consumers: Vec<Box<dyn LogConsumer>>,
    ) -> Self {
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
        Self { handle }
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
