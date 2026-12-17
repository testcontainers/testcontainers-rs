use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use tokio::sync::{mpsc, Notify, Semaphore};

use super::CleanupAttempt;
use crate::{
    core::{
        cleanup::{CleanupPolicy, ContainerResource},
        network::NetworkLease,
    },
    test_support::{Response, TestDocker},
};

async fn stop_and_remove(containers: &[Arc<ContainerResource>]) {
    futures::future::join_all(containers.iter().map(|resource| async move {
        let attempt = CleanupAttempt {
            resource: resource.clone(),
        };
        attempt.stop().await;
        attempt.remove().await;
    }))
    .await;
}

async fn force_remove(containers: &[Arc<ContainerResource>]) {
    futures::future::join_all(containers.iter().map(|resource| async move {
        CleanupAttempt {
            resource: resource.clone(),
        }
        .remove()
        .await;
    }))
    .await;
}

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
    let resource = ContainerResource::new(
        "stalled".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        Vec::new(),
    );
    super::register(resource.clone(), true);
    let cleanup = tokio::spawn(async move {
        stop_and_remove(&[resource]).await;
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
    let fast = ContainerResource::new(
        "fast".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        vec![Arc::new(network)],
    );
    let slow = ContainerResource::new(
        "slow".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        Vec::new(),
    );
    super::register(fast.clone(), true);
    super::register(slow.clone(), true);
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
                    tokio::select! {
                        () = stop_and_remove(&resources) => {},
                        () = escalate.notified() => force_remove(&resources).await,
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
        "confirmed container deletion must not be repeated"
    );
    assert_eq!(
        network_deletes.load(Ordering::SeqCst),
        1,
        "a cancelled best-effort attempt must not become retained retry work"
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
async fn watchdog_releases_ownership_without_waiting_for_a_paused_user_runtime() {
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
            ContainerResource::new("paused".to_owned(), docker.client.clone(), policy, leases);
        super::register(resource.clone(), true);
        let _removal_request = super::request_removal(&resource);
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
            "accepted explicit removal remains eligible for watchdog"
        );
        let recovered = tokio::time::timeout(Duration::from_secs(2), resource.try_remove()).await;
        release.add_permits(8);
        resume.send(()).unwrap();
        tokio::task::spawn_blocking(move || worker.join().unwrap())
            .await
            .unwrap();
        let ownership_released = recovered
            .expect("watchdog must not wait for the user's resource or network mutex")
            .unwrap();
        // The normal network attempt relinquishes ownership before its DELETE
        // responds. Watchdog neither waits for it nor issues a duplicate retry.
        assert!(ownership_released);
        super::unregister(resource.key());
        assert_eq!(
            containers.load(Ordering::SeqCst),
            if stall_network { 1 } else { 2 }
        );
        assert_eq!(
            networks.load(Ordering::SeqCst),
            if stall_network { 1 } else { 0 }
        );
    }
}

#[test]
fn late_registration_is_not_blocked_by_an_existing_cleanup_request() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "watchdog::tests::late_registration_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "re-executed with an isolated watchdog registry"]
async fn late_registration_child() {
    let slow_started = Arc::new(Notify::new());
    let fast_removed = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let docker = TestDocker::new({
        let slow_started = slow_started.clone();
        let fast_removed = fast_removed.clone();
        let release = release.clone();
        move |request| {
            let slow_started = slow_started.clone();
            let fast_removed = fast_removed.clone();
            let release = release.clone();
            async move {
                if request.path.contains("/containers/slow?") {
                    slow_started.notify_one();
                    release.acquire().await.unwrap().forget();
                } else if request.path.contains("/containers/late?") {
                    fast_removed.notify_one();
                }
                Response::new(204, "")
            }
        }
    })
    .await;
    let slow = ContainerResource::new(
        "slow".into(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        vec![],
    );
    super::register(slow, true);
    super::registry::close();
    let draining = tokio::spawn(super::drain(true));
    tokio::time::timeout(Duration::from_secs(2), slow_started.notified())
        .await
        .unwrap();
    let late = ContainerResource::new(
        "late".into(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        vec![],
    );
    super::register(late, true);
    let attempted = tokio::time::timeout(Duration::from_secs(2), fast_removed.notified()).await;
    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(2), draining)
        .await
        .unwrap()
        .unwrap();
    attempted.expect("late IDs must receive a removal attempt while an earlier request stalls");
}

#[tokio::test]
async fn independent_network_cleanup_is_polled_concurrently() {
    let second_deleted = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let docker = TestDocker::new({
        let second_deleted = second_deleted.clone();
        let release = release.clone();
        move |request| {
            let second_deleted = second_deleted.clone();
            let release = release.clone();
            async move {
                if request.method == "GET" {
                    return Response::new(200, "[]");
                }
                if request.path.ends_with("/networks/create") {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    return Response::new(
                        201,
                        serde_json::json!({"Id":body["Name"],"Warning":""}).to_string(),
                    );
                }
                if request.path.ends_with("/networks/first") {
                    release.acquire().await.unwrap().forget();
                } else if request.path.ends_with("/networks/second") {
                    second_deleted.notify_one();
                }
                Response::new(204, "")
            }
        }
    })
    .await;
    let mut leases = Vec::new();
    for name in ["first", "second"] {
        leases.push(Arc::new(
            NetworkLease::acquire(name, docker.client.clone())
                .await
                .unwrap()
                .unwrap(),
        ));
    }
    let resource = ContainerResource::new(
        "multi-network".into(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        leases,
    );
    let cleanup = tokio::spawn(async move { resource.try_remove().await });
    let attempted = tokio::time::timeout(Duration::from_secs(2), second_deleted.notified()).await;
    release.add_permits(1);
    assert!(cleanup.await.unwrap().unwrap());
    attempted.expect("the second network must not wait for the first DELETE");
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn explicit_removal_is_visible_before_its_spawned_task_runs() {
    use crate::{ContainerAsync, GenericImage};
    let deletes = Arc::new(AtomicUsize::new(0));
    let docker = TestDocker::new({
        let deletes = deletes.clone();
        move |_| {
            let deletes = deletes.clone();
            async move {
                deletes.fetch_add(1, Ordering::SeqCst);
                Response::new(204, "")
            }
        }
    })
    .await;
    let resource = ContainerResource::new(
        "accepted-rm".into(),
        docker.client.clone(),
        CleanupPolicy::Persistent,
        vec![],
    );
    super::register(resource.clone(), true);
    let container = ContainerAsync::construct(
        resource.clone(),
        GenericImage::new("unused", "unused").into(),
        #[cfg(feature = "host-port-exposure")]
        None,
    );
    let mut removal = Box::pin(container.rm());
    tokio::select! {
        biased;
        _ = &mut removal => panic!("spawned removal cannot run in this poll"),
        () = std::future::ready(()) => {},
    }
    drop(removal);
    let recorded = super::registry::snapshot()
        .0
        .iter()
        .any(|entry| entry.key() == resource.key());
    let before_task_poll = deletes.load(Ordering::SeqCst);
    resource.remove().await.unwrap();
    super::unregister(resource.key());
    assert!(
        recorded,
        "an accepted rm must already be eligible for watchdog"
    );
    assert_eq!(before_task_poll, 0);
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn completed_failed_removal_does_not_change_persistent_policy() {
    use crate::{ContainerAsync, GenericImage};
    let stopping = Arc::new(Notify::new());
    let release_stop = Arc::new(Semaphore::new(0));
    let deletes = Arc::new(AtomicUsize::new(0));
    let docker = TestDocker::new({
        let stopping = stopping.clone();
        let release_stop = release_stop.clone();
        let deletes = deletes.clone();
        move |request| {
            let stopping = stopping.clone();
            let release_stop = release_stop.clone();
            let deletes = deletes.clone();
            async move {
                if request.path.contains("/stop?") {
                    stopping.notify_one();
                    release_stop.acquire().await.unwrap().forget();
                    return Response::new(204, "");
                }
                deletes.fetch_add(1, Ordering::SeqCst);
                Response::new(500, r#"{"message":"removal failed"}"#)
            }
        }
    })
    .await;
    let resource = ContainerResource::new(
        "failed-rm".into(),
        docker.client.clone(),
        CleanupPolicy::Persistent,
        vec![],
    );
    super::register(resource.clone(), true);
    let eligible = || {
        super::registry::snapshot()
            .0
            .iter()
            .any(|entry| entry.key() == resource.key())
    };
    let first = super::request_removal(&resource);
    let second = super::request_removal(&resource);
    drop(first);
    assert!(
        eligible(),
        "completing one operation cannot clear another's handoff"
    );
    // Keep the second operation alive while watchdog queues a graceful stop.
    let queued = tokio::spawn({
        let resource = resource.clone();
        async move {
            let attempt = CleanupAttempt { resource };
            attempt.stop().await;
            attempt.remove().await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), stopping.notified())
        .await
        .unwrap();
    let container = ContainerAsync::construct(
        resource.clone(),
        GenericImage::new("unused", "unused").into(),
        #[cfg(feature = "host-port-exposure")]
        None,
    );
    assert!(container.rm().await.is_err());
    drop(second);
    release_stop.add_permits(1);
    let dispatched = tokio::time::timeout(Duration::from_secs(2), queued)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !dispatched,
        "a skipped DELETE must not consume the phase's attempt"
    );
    assert_eq!(
        deletes.load(Ordering::SeqCst),
        1,
        "queued watchdog removal must recheck policy after stop"
    );
    let renewed = super::request_removal(&resource);
    assert!(
        CleanupAttempt {
            resource: resource.clone()
        }
        .remove()
        .await
    );
    drop(renewed);
    assert_eq!(
        deletes.load(Ordering::SeqCst),
        2,
        "a renewed request still receives an actual DELETE"
    );
    let acquisition = resource.acquire().await.unwrap();
    let preserved = !eligible();
    drop(acquisition);
    resource.confirm_removed().await.unwrap();
    let absent_is_eligible = eligible();
    super::unregister(resource.key());
    assert!(
        preserved,
        "failed rm must restore persistent interrupt policy on reacquisition"
    );
    assert!(
        absent_is_eligible,
        "a confirmed-absent container must not preserve leftover network ownership"
    );
}
