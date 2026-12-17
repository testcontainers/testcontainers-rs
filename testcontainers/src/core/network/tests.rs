use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use tokio::sync::Notify;

use super::*;
use crate::test_support::{Response, TestDocker};

#[tokio::test]
async fn deletion_and_new_ownership_are_serialized_only_for_the_same_network() {
    let deleting = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let creations = Arc::new(AtomicUsize::new(0));
    let deletions = Arc::new(AtomicUsize::new(0));
    let first_removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let docker = TestDocker::new({
        let deleting = deleting.clone();
        let release = release.clone();
        let creations = creations.clone();
        let deletions = deletions.clone();
        let first_removed = first_removed.clone();
        move |request| {
            let deleting = deleting.clone();
            let release = release.clone();
            let creations = creations.clone();
            let deletions = deletions.clone();
            let first_removed = first_removed.clone();
            async move {
                if request.method == "GET" && request.path.ends_with("/networks") {
                    return Response::new(200, "[]");
                }
                if request.path.ends_with("/networks/create") {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    let name = body["Name"].as_str().unwrap();
                    let id = if name == "serial" {
                        format!("serial-{}", creations.fetch_add(1, Ordering::SeqCst) + 1)
                    } else {
                        name.to_owned()
                    };
                    return Response::new(
                        201,
                        serde_json::json!({"Id": id, "Warning": ""}).to_string(),
                    );
                }
                if request.method == "GET" && request.path.contains("/networks/serial-1") {
                    return if first_removed.load(Ordering::SeqCst) { Response::new(404, r#"{"message":"removed"}"#) }
                    else { Response::new(200, r#"{"Id":"serial-1","Name":"serial"}"#) };
                }
                if request.method == "GET" && request.path.contains("/networks/serial-") {
                    let generation = creations.load(Ordering::SeqCst);
                    return if generation == 1 && first_removed.load(Ordering::SeqCst) { Response::new(404, r#"{"message":"removed"}"#) }
                    else { Response::new(200, serde_json::json!({"Id": format!("serial-{generation}"), "Name": "serial"}).to_string()) };
                }
                if request.method == "DELETE" && request.path.contains("/networks/serial-") {
                    if deletions.fetch_add(1, Ordering::SeqCst) == 0 {
                        deleting.notify_one();
                        release.notified().await;
                        first_removed.store(true, Ordering::SeqCst);
                    }
                    return Response::new(204, "");
                }
                if request.method == "DELETE" {
                    return Response::new(204, "");
                }
                panic!("unexpected request {}", request.path);
            }
        }
    })
    .await;
    let first = NetworkLease::acquire("serial", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let removing = tokio::spawn(async move { first.release().await });
    tokio::time::timeout(Duration::from_secs(5), deleting.notified())
        .await
        .unwrap();
    let by_id: Vec<_> = ["serial-1", "serial-"]
        .into_iter()
        .map(|selector| {
            let client = docker.client.clone();
            tokio::spawn(async move { NetworkLease::managed(selector, client).await })
        })
        .collect();
    let mut next = tokio::spawn({
        let client = docker.client.clone();
        async move { NetworkLease::acquire("serial", client).await }
    });
    let early = tokio::select! {
        result = &mut next => Some(result.unwrap()),
        () = tokio::time::sleep(Duration::from_millis(100)) => None,
    };
    let was_pending = early.is_none();
    let ids_were_pending = by_id.iter().all(|task| !task.is_finished());
    let independent = tokio::time::timeout(
        Duration::from_secs(2),
        NetworkLease::acquire("independent", docker.client.clone()),
    )
    .await;
    let before_release = creations.load(Ordering::SeqCst);
    // Unblock deletion before assertions, so a regression cannot strand cleanup.
    release.notify_one();
    removing.await.unwrap().unwrap();
    for (index, task) in by_id.into_iter().enumerate() {
        let result = task.await.unwrap();
        if index == 0 {
            assert!(
                matches!(
                    result,
                    Err(ClientError::InspectNetwork(
                        BollardError::DockerResponseServerError {
                            status_code: 404,
                            ..
                        }
                    ))
                ),
                "the full removed ID must fail lookup"
            );
        } else {
            match result {
                Ok(Some(borrowed)) => borrowed.release().await.unwrap(),
                Ok(None)
                | Err(ClientError::InspectNetwork(BollardError::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => {}
                Err(error) => panic!("unexpected prefix lookup error: {error}"),
            }
        }
    }
    let next = match early {
        Some(result) => result,
        None => next.await.unwrap(),
    }
    .unwrap()
    .unwrap();
    let independent = independent
        .expect("another network must not wait for deletion")
        .unwrap()
        .unwrap();
    assert!(was_pending, "same-name acquisition must wait for deletion");
    assert!(
        ids_were_pending,
        "full-ID and prefix lookup must wait for deletion"
    );
    assert_eq!(
        before_release, 1,
        "the same name must wait until deletion finishes"
    );
    next.release().await.unwrap();
    independent.release().await.unwrap();
    assert_eq!(creations.load(Ordering::SeqCst), 2);
    assert_eq!(deletions.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_deletion_does_not_prevent_using_the_surviving_network() {
    let created = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deletes = Arc::new(AtomicUsize::new(0));
    let docker = TestDocker::new({
        let created = created.clone();
        let deletes = deletes.clone();
        move |request| {
            let created = created.clone();
            let deletes = deletes.clone();
            async move {
                if request.path.ends_with("/networks") {
                    return Response::new(
                        200,
                        if created.load(Ordering::SeqCst) {
                            r#"[{"Name":"retained"}]"#
                        } else {
                            "[]"
                        },
                    );
                }
                if request.path.ends_with("/networks/create") {
                    created.store(true, Ordering::SeqCst);
                    return Response::new(201, r#"{"Id":"retained-id","Warning":""}"#);
                }
                if request.method == "DELETE" {
                    deletes.fetch_add(1, Ordering::SeqCst);
                    return Response::new(403, r#"{"message":"network has active endpoints"}"#);
                }
                panic!("unexpected request {}", request.path);
            }
        }
    })
    .await;
    let lease = NetworkLease::acquire("retained", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(lease.release().await.is_err());
    assert!(lease.released());
    // Failed cleanup has no destructor retry, even if another operation owns
    // the name gate on this current-thread runtime.
    let slot = lease.slot.gate().clone();
    let gate = slot.lock().await;
    lease.release().await.unwrap();
    assert!(lease.try_release().await.unwrap());
    drop(lease);
    drop(gate);
    let next = NetworkLease::acquire("retained", docker.client.clone())
        .await
        .unwrap();
    assert!(
        next.is_none(),
        "surviving network is external after the cleanup attempt"
    );
    assert_eq!(
        deletes.load(Ordering::SeqCst),
        1,
        "starting must not retry deletion"
    );
}

#[tokio::test]
async fn dropping_a_lease_is_passive_even_while_its_network_gate_is_held() {
    let deletes = Arc::new(AtomicUsize::new(0));
    let docker = TestDocker::new({
        let deletes = deletes.clone();
        move |request| {
            let deletes = deletes.clone();
            async move {
                if request.path.ends_with("/networks") {
                    return Response::new(200, "[]");
                }
                if request.path.ends_with("/networks/create") {
                    return Response::new(201, r#"{"Id":"passive-id","Warning":""}"#);
                }
                if request.method == "DELETE" {
                    deletes.fetch_add(1, Ordering::SeqCst);
                }
                Response::new(204, "")
            }
        }
    })
    .await;
    let lease = NetworkLease::acquire("passive", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let slot = lease.slot.gate().clone();
    let gate = slot.lock().await;
    drop(lease);
    drop(gate);
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn replacing_an_externally_removed_network_does_not_lose_the_new_generation() {
    let created = Arc::new(AtomicUsize::new(0));
    let deleting = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let docker = TestDocker::new({
        let created = created.clone();
        let deleting = deleting.clone();
        let release = release.clone();
        move |request| {
            let created = created.clone();
            let deleting = deleting.clone();
            let release = release.clone();
            async move {
                if request.path.ends_with("/networks") { return Response::new(200, "[]"); }
                if request.path.ends_with("/networks/create") {
                    let generation = created.fetch_add(1, Ordering::SeqCst) + 1;
                    return Response::new(201, serde_json::json!({"Id": format!("generation-{generation}"), "Warning": ""}).to_string());
                }
                if request.path.contains("/networks/generation-1") {
                    if request.method == "DELETE" {
                        deleting.notify_one();
                        release.notified().await;
                    }
                    return Response::new(404, r#"{"message":"removed externally"}"#);
                }
                if request.path.contains("/networks/generation-2") {
                    return if request.method == "GET" {
                        Response::new(200, r#"{"Id":"generation-2","Name":"generations"}"#)
                    } else { Response::new(204, "") };
                }
                panic!("unexpected request {}", request.path);
            }
        }
    }).await;
    let old = NetworkLease::acquire("generations", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let replacement = NetworkLease::acquire("generations", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let removing = tokio::spawn(async move { old.release().await });
    tokio::time::timeout(Duration::from_secs(5), deleting.notified())
        .await
        .unwrap();
    let borrower = tokio::time::timeout(
        Duration::from_secs(2),
        NetworkLease::acquire("generations", docker.client.clone()),
    )
    .await;
    // Release cleanup before assertions so a regression cannot strand the test.
    release.notify_one();
    removing.await.unwrap().unwrap();
    let borrower = borrower
        .expect("old-ID deletion must not block replacement ownership")
        .unwrap()
        .unwrap();
    assert_eq!(created.load(Ordering::SeqCst), 2);
    assert!(Arc::ptr_eq(
        replacement.state.lock().unwrap().as_ref().unwrap(),
        borrower.state.lock().unwrap().as_ref().unwrap(),
    ));
    replacement.release().await.unwrap();
    borrower.release().await.unwrap();
}

#[tokio::test]
async fn managed_lookup_respects_docker_resolution_of_known_prefixes() {
    let docker = TestDocker::new(|request| async move {
        if request.path.ends_with("/networks") {
            return Response::new(200, "[]");
        }
        if request.path.ends_with("/networks/create") {
            return Response::new(201, r#"{"Id":"local-network-id","Warning":""}"#);
        }
        if request.method == "GET" && request.path.contains("/networks/local-network-id") {
            return Response::new(200, r#"{"Id":"local-network-id","Name":"local"}"#);
        }
        if request.method == "GET" && request.path.contains("/networks/local-network") {
            return Response::new(200, r#"{"Id":"external-id","Name":"local-network"}"#);
        }
        if request.method == "GET" && request.path.contains("/networks/external") {
            return Response::new(200, r#"{"Id":"external-id","Name":"external"}"#);
        }
        if request.method == "DELETE" {
            return Response::new(204, "");
        }
        Response::new(404, r#"{"message":"no such network"}"#)
    })
    .await;
    assert!(NetworkLease::managed("external", docker.client.clone())
        .await
        .unwrap()
        .is_none());
    let owner = NetworkLease::acquire("local", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let borrower = NetworkLease::managed("local-network-id", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let gate = owner.slot.gate().lock().await;
    let external = tokio::time::timeout(
        Duration::from_secs(2),
        NetworkLease::managed("local-network", docker.client.clone()),
    )
    .await;
    drop(gate);
    assert!(external
        .expect("external exact name must not wait on the unrelated ID prefix gate")
        .unwrap()
        .is_none());
    owner.release().await.unwrap();
    borrower.release().await.unwrap();
    assert!(
        NetworkLease::managed("local-network-id", docker.client.clone())
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn concurrent_last_slot_handles_retire_their_registry_entry() {
    for iteration in 0..64 {
        let key = NetworkKey {
            docker_host: "retirement-test".into(),
            name: iteration.to_string(),
        };
        let first = NetworkRegistry::slot(key.clone(), true).unwrap();
        let id = format!("retired-{iteration}");
        *first.gate().blocking_lock() = Some(CachedNetwork {
            id: id.clone(),
            network: Weak::new(),
        });
        NETWORKS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .ids
            .insert((key.docker_host.clone(), id.clone()), key.name.clone());
        let second = NetworkRegistry::slot(key.clone(), false).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let worker = std::thread::spawn({
            let barrier = barrier.clone();
            move || {
                barrier.wait();
                drop(first);
            }
        });
        barrier.wait();
        drop(second);
        worker.join().unwrap();
        assert!(NetworkRegistry::slot(key.clone(), false).is_none());
        assert!(!NETWORKS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .ids
            .contains_key(&(key.docker_host, id)));
    }
}

#[tokio::test]
async fn docker_resolves_a_prefix_shared_by_live_and_externally_removed_cached_ids() {
    let live_id = Arc::new(std::sync::Mutex::new(String::new()));
    let docker = TestDocker::new({
        let live_id = live_id.clone();
        move |request| {
            let live_id = live_id.clone();
            async move {
                if request.path.ends_with("/networks") {
                    return Response::new(200, "[]");
                }
                if request.path.ends_with("/networks/create") {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    let id = format!("shared-prefix-{}", body["Name"].as_str().unwrap());
                    return Response::new(
                        201,
                        serde_json::json!({"Id": id, "Warning": ""}).to_string(),
                    );
                }
                if request.method == "GET" && request.path.contains("/networks/shared-prefix") {
                    return Response::new(
                        200,
                        serde_json::json!({"Id": *live_id.lock().unwrap()}).to_string(),
                    );
                }
                if request.method == "DELETE" {
                    return Response::new(204, "");
                }
                panic!("unexpected request {}", request.path);
            }
        }
    })
    .await;
    let removed = NetworkLease::acquire("removed", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let live = NetworkLease::acquire("live", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    *live_id.lock().unwrap() = live.state.lock().unwrap().as_ref().unwrap().id.clone();
    let shadow_name = live_id.lock().unwrap().clone();
    let shadow =
        NetworkRegistry::slot(NetworkLease::key(shadow_name, &docker.client), true).unwrap();
    let candidate =
        NetworkRegistry::slot(NetworkLease::key("removed".into(), &docker.client), false).unwrap();
    let gate = candidate.gate().lock().await;
    let borrowed = tokio::time::timeout(
        Duration::from_secs(2),
        NetworkLease::managed("shared-prefix", docker.client.clone()),
    )
    .await;
    drop(gate);
    let borrowed = borrowed
        .expect("stale unrelated prefix candidate must not block the live network")
        .unwrap()
        .unwrap();
    drop(candidate);
    assert!(Arc::ptr_eq(
        live.state.lock().unwrap().as_ref().unwrap(),
        borrowed.state.lock().unwrap().as_ref().unwrap()
    ));
    removed.release().await.unwrap();
    live.release().await.unwrap();
    borrowed.release().await.unwrap();
    drop(shadow);
}

#[tokio::test]
async fn managed_lookup_waits_for_creation_to_publish_its_authoritative_id() {
    for (selector, initially_visible) in
        [("pending", false), ("pending", true), ("pending-id", true)]
    {
        let visible = Arc::new(std::sync::atomic::AtomicBool::new(initially_visible));
        let creating = Arc::new(Notify::new());
        let publish = Arc::new(Notify::new());
        let docker = TestDocker::new({
            let visible = visible.clone();
            let creating = creating.clone();
            let publish = publish.clone();
            move |request| {
                let visible = visible.clone();
                let creating = creating.clone();
                let publish = publish.clone();
                async move {
                    if request.path.ends_with("/networks") {
                        return Response::new(200, "[]");
                    }
                    if request.path.ends_with("/networks/create") {
                        creating.notify_one();
                        publish.notified().await;
                        visible.store(true, Ordering::SeqCst);
                        return Response::new(201, r#"{"Id":"pending-id","Warning":""}"#);
                    }
                    if request.method == "GET" {
                        return if visible.load(Ordering::SeqCst) {
                            Response::new(200, r#"{"Id":"pending-id","Name":"pending"}"#)
                        } else {
                            Response::new(404, r#"{"message":"not yet created"}"#)
                        };
                    }
                    Response::new(204, "")
                }
            }
        })
        .await;
        let owner = tokio::spawn({
            let client = docker.client.clone();
            async move { NetworkLease::acquire("pending", client).await }
        });
        creating.notified().await;
        let mut borrower = Box::pin(NetworkLease::managed(selector, docker.client.clone()));
        let early = tokio::time::timeout(Duration::from_millis(100), &mut borrower).await;
        publish.notify_one();
        let owner = owner.await.unwrap().unwrap().unwrap();
        assert!(early.is_err(), "lookup must wait for publication");
        let borrower = borrower
            .await
            .unwrap()
            .expect("published ownership must be shared");
        owner.release().await.unwrap();
        borrower.release().await.unwrap();
    }
}

#[tokio::test]
async fn missing_network_selector_is_an_error_not_external_ownership() {
    let docker =
        TestDocker::new(|_| async { Response::new(404, r#"{"message":"no such network"}"#) }).await;
    assert!(matches!(
        NetworkLease::managed("missing", docker.client.clone()).await,
        Err(ClientError::InspectNetwork(
            BollardError::DockerResponseServerError {
                status_code: 404,
                ..
            }
        ))
    ));
}
