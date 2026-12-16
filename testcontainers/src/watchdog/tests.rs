use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use tokio::sync::{mpsc, Notify, Semaphore};

use super::ContainerCleanup;
use crate::{
    core::{
        cleanup::{CleanupPolicy, ContainerResource},
        network::NetworkLease,
    },
    test_support::{Response, TestDocker},
};

#[tokio::test]
async fn removal_goes_ahead_when_the_stop_request_stalls() {
    let (sender, mut removals) = mpsc::unbounded_channel();
    let docker = TestDocker::new(move |request| {
        let sender = sender.clone();
        async move {
            if request.method == "DELETE" {
                sender.send(request.path).unwrap();
                Response::new(204, "")
            } else {
                std::future::pending().await
            }
        }
    })
    .await;
    let resource = ContainerResource::created(
        "stalled".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        Vec::new(),
    );
    let cleanup = tokio::spawn(async move {
        ContainerCleanup {
            containers: &[resource],
        }
        .stop_and_remove()
        .await;
    });
    let target = tokio::time::timeout(Duration::from_secs(10), removals.recv())
        .await
        .expect("removal within nextest grace")
        .unwrap();
    assert!(target.starts_with("/v1.45/containers/stalled?"), "{target}");
    cleanup.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_network_cleanup_keeps_interrupt_escalation_pollable() {
    let network_started = Arc::new(Notify::new());
    let release_network = Arc::new(Semaphore::new(0));
    let escalate = Arc::new(Notify::new());
    let fast_deletes = Arc::new(AtomicUsize::new(0));
    let network_deletes = Arc::new(AtomicUsize::new(0));
    let (sender, mut removals) = mpsc::unbounded_channel();
    let docker = TestDocker::new({
        let started = network_started.clone();
        let release = release_network.clone();
        let fast_deletes = fast_deletes.clone();
        let network_deletes = network_deletes.clone();
        move |request| {
            let started = started.clone();
            let release = release.clone();
            let sender = sender.clone();
            let fast_deletes = fast_deletes.clone();
            let network_deletes = network_deletes.clone();
            async move {
                if request.method == "GET" && request.path.ends_with("/networks") {
                    return Response::new(200, "[]");
                }
                if request.path.ends_with("/networks/create") {
                    return Response::new(201, r#"{"Id":"slow-network-id","Warning":""}"#);
                }
                if request.method == "DELETE" && request.path.contains("/networks/") {
                    network_deletes.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    release.acquire().await.unwrap().forget();
                    return Response::new(204, "");
                }
                if request.method == "DELETE" {
                    if request.path.contains("/containers/fast?") {
                        fast_deletes.fetch_add(1, Ordering::SeqCst);
                    }
                    sender.send(request.path).unwrap();
                    return Response::new(204, "");
                }
                if request.path.contains("/containers/slow/stop") {
                    return std::future::pending().await;
                }
                Response::new(204, "")
            }
        }
    })
    .await;
    let network = NetworkLease::acquire("slow-network", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let fast = ContainerResource::created(
        "fast".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        vec![Arc::new(network)],
    );
    let slow = ContainerResource::created(
        "slow".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        Vec::new(),
    );
    // Match the actual watchdog executor, rather than relying on a test worker
    // being able to poll other tasks while this future is synchronously blocked.
    let worker = std::thread::spawn({
        let escalate = escalate.clone();
        move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let resources = [fast, slow];
                    let cleanup = ContainerCleanup {
                        containers: &resources,
                    };
                    tokio::select! {
                        () = cleanup.stop_and_remove() => {},
                        () = escalate.notified() => cleanup.force_remove().await,
                    }
                })
        }
    });
    tokio::time::timeout(Duration::from_secs(5), network_started.notified())
        .await
        .unwrap();
    escalate.notify_one();
    let slow_removed = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(path) = removals.recv().await {
            if path.contains("/containers/slow?") {
                return;
            }
        }
        panic!("removal events closed");
    })
    .await;
    // Always release the fake daemon before asserting, including on regression.
    release_network.add_permits(8);
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || worker.join().unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        slow_removed.is_ok(),
        "second interrupt must remove the other container while network deletion waits"
    );
    assert_eq!(
        fast_deletes.load(Ordering::SeqCst),
        1,
        "escalation must await the existing removal operation"
    );
    assert_eq!(
        network_deletes.load(Ordering::SeqCst),
        2,
        "escalation retries the cancelled network request"
    );
}

#[cfg(all(feature = "watchdog", feature = "reusable-containers"))]
#[test]
fn interrupt_during_real_startup_rejects_success_and_releases_dependencies() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env("TESTCONTAINERS_COMMAND", "remove")
        .args([
            "watchdog::tests::interrupted_startup_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(all(feature = "watchdog", feature = "reusable-containers"))]
#[tokio::test]
#[ignore = "re-executed with an isolated process-wide shutdown state"]
async fn interrupted_startup_child() {
    use std::time::Duration;

    use tokio::sync::Notify;

    use crate::{
        core::{ContainerState, ExecCommand, ImageSelection, WaitFor},
        runners::AsyncRunner,
        ImageExt, ReuseDirective,
    };

    struct PausedImage {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }
    impl crate::Image for PausedImage {
        fn name(&self) -> &str {
            "alpine"
        }
        fn image_selection(&self) -> ImageSelection {
            ImageSelection::from_tag("3.22")
        }
        fn ready_conditions(&self) -> Vec<WaitFor> {
            vec![]
        }
        fn cmd(&self) -> impl IntoIterator<Item = impl Into<std::borrow::Cow<'_, str>>> {
            ["sleep", "120"]
        }
        async fn exec_after_start_async(
            &self,
            _state: ContainerState,
        ) -> crate::core::error::Result<Vec<ExecCommand>> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(vec![])
        }
    }
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let network = format!("tc-interrupted-start-{}", std::process::id());
    let starting = tokio::spawn(
        PausedImage {
            entered: entered.clone(),
            release: release.clone(),
        }
        .with_network(&network)
        .with_reuse(ReuseDirective::Always)
        .start(),
    );
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .unwrap();
    let selected = {
        super::registry::close();
        super::registry::snapshot().0
    };
    release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(10), starting)
        .await
        .unwrap()
        .unwrap();
    let rejected = result.is_err();
    // Clean up even if startup unexpectedly returned a successful reusable handle.
    for resource in &selected {
        resource.remove().await.unwrap();
    }
    assert!(
        rejected,
        "startup selected for cleanup must not report success"
    );
    assert_eq!(selected.len(), 1);
    assert!(!selected[0].client().network_exists(&network).await.unwrap());
    assert!(crate::GenericImage::new("must-not-be-created", "unused")
        .start()
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchdog_recovers_cleanup_from_a_user_runtime_that_is_not_being_driven() {
    use std::sync::mpsc as blocking;
    for stall_network in [false, true] {
        let reached = Arc::new(Notify::new());
        let paused = Arc::new(Notify::new());
        let release = Arc::new(Semaphore::new(0));
        let containers = Arc::new(AtomicUsize::new(0));
        let networks = Arc::new(AtomicUsize::new(0));
        let docker = TestDocker::new({
            let reached = reached.clone();
            let release = release.clone();
            let containers = containers.clone();
            let networks = networks.clone();
            move |request| {
                let reached = reached.clone();
                let release = release.clone();
                let containers = containers.clone();
                let networks = networks.clone();
                async move {
                    if request.method == "GET" {
                        return Response::new(200, "[]");
                    }
                    if request.path.ends_with("/networks/create") {
                        return Response::new(201, r#"{"Id":"paused-network","Warning":""}"#);
                    }
                    let first = if request.path.contains("/containers/") {
                        containers.fetch_add(1, Ordering::SeqCst) == 0 && !stall_network
                    } else {
                        networks.fetch_add(1, Ordering::SeqCst) == 0 && stall_network
                    };
                    if first {
                        reached.notify_one();
                        release.acquire().await.unwrap().forget();
                    }
                    Response::new(204, "")
                }
            }
        })
        .await;
        let leases = if stall_network {
            vec![Arc::new(
                NetworkLease::acquire("paused-network", docker.client.clone())
                    .await
                    .unwrap()
                    .unwrap(),
            )]
        } else {
            Vec::new()
        };
        #[cfg(feature = "reusable-containers")]
        let policy = CleanupPolicy::Persistent;
        #[cfg(not(feature = "reusable-containers"))]
        let policy = CleanupPolicy::OnDrop;
        let resource =
            ContainerResource::created("paused".to_owned(), docker.client.clone(), policy, leases);
        resource.finish_startup().unwrap();
        let (resume, resume_rx) = blocking::channel();
        let worker = std::thread::spawn({
            let resource = resource.clone();
            let paused = paused.clone();
            move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let job = runtime.spawn(async move { resource.remove().await });
                runtime.block_on(reached.notified());
                paused.notify_one();
                // Keep the runtime alive but deliberately do not drive it.
                let _ = resume_rx.recv_timeout(Duration::from_secs(5));
                runtime.block_on(job).unwrap().unwrap();
            }
        });
        tokio::time::timeout(Duration::from_secs(5), paused.notified())
            .await
            .unwrap();
        assert!(
            super::registry::snapshot()
                .0
                .iter()
                .any(|entry| entry.key() == resource.key()),
            "pending network cleanup must remain visible after container deletion"
        );
        let recovered =
            tokio::time::timeout(Duration::from_secs(2), resource.remove_for_watchdog()).await;
        release.add_permits(8);
        resume.send(()).unwrap();
        tokio::task::spawn_blocking(move || worker.join().unwrap())
            .await
            .unwrap();
        recovered
            .expect("watchdog must not wait for the user's resource or network mutex")
            .unwrap();
        assert_eq!(
            containers.load(Ordering::SeqCst),
            if stall_network { 1 } else { 2 }
        );
        assert_eq!(
            networks.load(Ordering::SeqCst),
            if stall_network { 2 } else { 0 }
        );
    }
}
