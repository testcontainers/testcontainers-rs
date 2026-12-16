use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use tokio::sync::{mpsc, Notify};

use super::ContainerCleanup;
use crate::core::{
    cleanup::{CleanupPolicy, ContainerResource},
    client::test_server::{Response, TestDocker},
    network::NetworkLease,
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
    let release_network = Arc::new(Notify::new());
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
                    release.notified().await;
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
        vec![network],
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
    release_network.notify_one();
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
    assert_eq!(network_deletes.load(Ordering::SeqCst), 1);
}
