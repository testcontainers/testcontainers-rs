use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use tokio::sync::Notify;

use super::*;
use crate::core::client::test_server::{Response, TestDocker};

#[tokio::test]
async fn deletion_and_new_ownership_are_serialized_only_for_the_same_network() {
    let deleting = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let creations = Arc::new(AtomicUsize::new(0));
    let deletions = Arc::new(AtomicUsize::new(0));
    let docker = TestDocker::new({
        let deleting = deleting.clone();
        let release = release.clone();
        let creations = creations.clone();
        let deletions = deletions.clone();
        move |request| {
            let deleting = deleting.clone();
            let release = release.clone();
            let creations = creations.clone();
            let deletions = deletions.clone();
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
                if request.method == "DELETE" && request.path.contains("/networks/serial-") {
                    if deletions.fetch_add(1, Ordering::SeqCst) == 0 {
                        deleting.notify_one();
                        release.notified().await;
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
    let removing = tokio::spawn(first.release());
    tokio::time::timeout(Duration::from_secs(5), deleting.notified())
        .await
        .unwrap();
    let next = tokio::spawn(NetworkLease::acquire("serial", docker.client.clone()));
    let independent = tokio::time::timeout(
        Duration::from_secs(2),
        NetworkLease::acquire("independent", docker.client.clone()),
    )
    .await;
    let before_release = creations.load(Ordering::SeqCst);
    // Unblock deletion before assertions, so a regression cannot strand cleanup.
    release.notify_one();
    removing.await.unwrap();
    let next = next.await.unwrap().unwrap().unwrap();
    let independent = independent
        .expect("another network must not wait for deletion")
        .unwrap()
        .unwrap();
    assert_eq!(
        before_release, 1,
        "the same name must wait until deletion finishes"
    );
    assert_eq!(next.0.as_ref().unwrap().network.id, "serial-2");
    next.release().await;
    independent.release().await;
    assert_eq!(creations.load(Ordering::SeqCst), 2);
    assert_eq!(deletions.load(Ordering::SeqCst), 2);
}
