use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

use futures::future::BoxFuture;
use testcontainers::{
    core::{
        logs::{consumer::LogConsumer, LogFrame},
        WaitFor,
    },
    runners::AsyncRunner,
    GenericImage, ImageExt,
};

struct SlowConsumer(Arc<AtomicUsize>);

impl LogConsumer for SlowConsumer {
    fn accept<'a>(&'a self, frame: &'a LogFrame) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.0.fetch_add(
                frame.bytes().iter().filter(|&&byte| byte == b'\n').count(),
                Ordering::SeqCst,
            );
        })
    }
}

fn image() -> GenericImage {
    GenericImage::new("alpine", "3.22").with_wait_for(WaitFor::message_on_stdout("DONE"))
}

const COMMAND: [&str; 3] = [
    "sh",
    "-c",
    "i=0; while [ $i -lt 20 ]; do echo line; i=$((i+1)); done; echo DONE; exec sleep 3600",
];

fn bounded_test(test: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = sender.send(test());
    });
    receiver
        .recv_timeout(Duration::from_secs(90))
        .expect("container cleanup must not deadlock")
        .expect("container cleanup failed");
}

async fn drain_on_removal(explicit: bool) -> anyhow::Result<()> {
    let lines = Arc::new(AtomicUsize::new(0));
    let container = image()
        .with_cmd(COMMAND)
        .with_log_consumer(SlowConsumer(lines.clone()))
        .start()
        .await?;
    if explicit {
        container.rm().await?;
    } else {
        drop(container);
    }
    assert_eq!(
        lines.load(Ordering::SeqCst),
        21,
        "cleanup must drain pending log delivery"
    );
    Ok(())
}

#[test]
fn explicit_removal_drains_consumers_on_current_thread() {
    bounded_test(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(drain_on_removal(true))
    });
}

#[test]
fn current_thread_drop_removes_container_with_pending_consumer() {
    bounded_test(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let entered = Arc::new(tokio::sync::Notify::new());
                let container = image()
                    .with_cmd(COMMAND)
                    .with_log_consumer(StalledConsumer(entered.clone()))
                    .start()
                    .await?;
                tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
                let id = container.id().to_owned();
                drop(container);
                let docker = testcontainers::core::client::docker_client_instance().await?;
                let error = docker.inspect_container(&id, None).await.unwrap_err();
                assert!(matches!(
                    error,
                    testcontainers::bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }
                ));
                tokio::time::timeout(Duration::from_secs(10), async {
                    while Arc::strong_count(&entered) > 1 {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                Ok(())
            })
    });
}

#[test]
fn drop_drains_consumers_on_multi_thread() {
    bounded_test(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(drain_on_removal(false))
    });
}

#[test]
fn consumer_can_drop_another_container() {
    bounded_test(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(async {
                let other = image().with_cmd(COMMAND).start().await?;
                let other_id = other.id().to_owned();
                let other = std::sync::Mutex::new(Some(other));
                let container = image()
                    .with_cmd(COMMAND)
                    .with_log_consumer(move |_: &LogFrame| {
                        let container = other.lock().unwrap().take();
                        drop(container);
                    })
                    .start()
                    .await?;
                container.rm().await?;
                let docker = testcontainers::core::client::docker_client_instance().await?;
                let error = docker.inspect_container(&other_id, None).await.unwrap_err();
                assert!(matches!(
                    error,
                    testcontainers::bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }
                ));
                Ok(())
            })
    });
}

#[cfg(feature = "blocking")]
#[test]
fn blocking_drop_drains_consumers() {
    use testcontainers::runners::SyncRunner;
    bounded_test(|| {
        let lines = Arc::new(AtomicUsize::new(0));
        let container = SyncRunner::start(
            image()
                .with_cmd(COMMAND)
                .with_log_consumer(SlowConsumer(lines.clone())),
        )?;
        drop(container);
        assert_eq!(lines.load(Ordering::SeqCst), 21);
        Ok(())
    });
}

struct StalledConsumer(Arc<tokio::sync::Notify>);
impl LogConsumer for StalledConsumer {
    fn accept<'a>(&'a self, _: &'a LogFrame) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.0.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test]
async fn stalled_consumer_does_not_prevent_removal() -> anyhow::Result<()> {
    let entered = Arc::new(tokio::sync::Notify::new());
    let container = image()
        .with_cmd(COMMAND)
        .with_log_consumer(StalledConsumer(entered.clone()))
        .start()
        .await?;
    tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
    let id = container.id().to_owned();
    tokio::time::timeout(Duration::from_secs(15), container.rm()).await??;
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let error = docker.inspect_container(&id, None).await.unwrap_err();
    assert!(matches!(
        error,
        testcontainers::bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn daemon_auto_removal_is_successful_cleanup() -> anyhow::Result<()> {
    let entered = Arc::new(tokio::sync::Notify::new());
    let container = image()
        .with_cmd(COMMAND)
        .with_host_config_modifier(|config| config.auto_remove = Some(true))
        .with_log_consumer(StalledConsumer(entered.clone()))
        .start()
        .await?;
    tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
    let id = container.id().to_owned();
    tokio::time::timeout(Duration::from_secs(15), container.rm()).await??;
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let error = docker.inspect_container(&id, None).await.unwrap_err();
    assert!(matches!(
        error,
        testcontainers::bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn panicking_consumer_does_not_prevent_removal() -> anyhow::Result<()> {
    let container = image()
        .with_cmd(COMMAND)
        .with_log_consumer(|_: &LogFrame| panic!("test consumer failure"))
        .start()
        .await?;
    tokio::time::timeout(Duration::from_secs(15), container.rm()).await??;
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn dropping_reused_handle_keeps_container_running() -> anyhow::Result<()> {
    use testcontainers::ReuseDirective;
    let name = format!("testcontainers-log-reuse-{}", std::process::id());
    let owner = image()
        .with_cmd(COMMAND)
        .with_container_name(&name)
        .with_reuse(ReuseDirective::Always)
        .start()
        .await?;
    let handle = image()
        .with_cmd(COMMAND)
        .with_container_name(&name)
        .with_reuse(ReuseDirective::Always)
        .with_log_consumer(SlowConsumer(Arc::new(AtomicUsize::new(0))))
        .start()
        .await?;
    drop(handle);
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let details = docker.inspect_container(owner.id(), None).await?;
    let running = details.state.and_then(|state| state.running);
    owner.rm().await?;
    assert_eq!(running, Some(true));
    Ok(())
}

#[tokio::test]
async fn exited_container_logs_are_drained() -> anyhow::Result<()> {
    let lines = Arc::new(AtomicUsize::new(0));
    let container = image()
        .with_cmd([
            "sh",
            "-c",
            "i=0; while [ $i -lt 20 ]; do echo line; i=$((i+1)); done; echo DONE",
        ])
        .with_log_consumer(SlowConsumer(lines.clone()))
        .start()
        .await?;
    container.rm().await?;
    assert_eq!(lines.load(Ordering::SeqCst), 21);
    Ok(())
}

#[tokio::test]
async fn cancelled_removal_still_removes_container() -> anyhow::Result<()> {
    let entered = Arc::new(tokio::sync::Notify::new());
    let container = image()
        .with_cmd(COMMAND)
        .with_log_consumer(StalledConsumer(entered.clone()))
        .start()
        .await?;
    tokio::time::timeout(Duration::from_secs(10), entered.notified()).await?;
    let id = container.id().to_owned();
    let result = tokio::time::timeout(Duration::from_millis(100), container.rm()).await;
    assert!(
        result.is_err(),
        "stalled consumer must keep removal pending until cancellation"
    );
    let docker = testcontainers::core::client::docker_client_instance().await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match docker.inspect_container(&id, None).await {
                Err(testcontainers::bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                }) => break,
                Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                Err(error) => panic!("failed to inspect container during cleanup: {error}"),
            }
        }
    })
    .await
    .expect("owned cleanup must finish after the caller cancels");
    Ok(())
}
