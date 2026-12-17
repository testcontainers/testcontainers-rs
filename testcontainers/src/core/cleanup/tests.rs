use super::*;
use crate::{
    test_support::{Response, TestDocker},
    GenericImage, TestcontainersError,
};

#[test]
fn ordinary_containers_follow_the_global_command() {
    let request = ContainerRequest::from(GenericImage::new("alpine", "3.22"));
    assert_eq!(
        CleanupPolicy::for_request(Command::Remove, &request),
        CleanupPolicy::OnDrop
    );
    assert_eq!(
        CleanupPolicy::for_request(Command::Keep, &request),
        CleanupPolicy::Keep
    );
}

#[cfg(feature = "reusable-containers")]
#[test]
fn keep_overrides_every_reuse_directive() {
    use crate::{ImageExt, ReuseDirective};

    for (directive, policy) in [
        (ReuseDirective::Never, CleanupPolicy::OnDrop),
        (ReuseDirective::CurrentSession, CleanupPolicy::OnInterrupt),
        (ReuseDirective::Always, CleanupPolicy::Persistent),
    ] {
        let request = GenericImage::new("alpine", "3.22").with_reuse(directive);
        assert_eq!(
            CleanupPolicy::for_request(Command::Remove, &request),
            policy
        );
        assert_eq!(
            CleanupPolicy::for_request(Command::Keep, &request),
            CleanupPolicy::Keep
        );
    }
}

#[tokio::test]
async fn failed_removal_preserves_ownership_and_can_be_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::core::network::NetworkLease;

    let deletes = Arc::new(AtomicUsize::new(0));
    let networks = Arc::new(AtomicUsize::new(0));
    let docker = TestDocker::new({
        let deletes = deletes.clone();
        let networks = networks.clone();
        move |request| {
            let deletes = deletes.clone();
            let networks = networks.clone();
            async move {
                if request.method == "GET" && request.path.ends_with("/networks") {
                    return Response::new(200, "[]");
                }
                if request.path.ends_with("/networks/create") {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(body["Name"], "retry-network");
                    return Response::new(201, r#"{"Id":"retry-network-id","Warning":""}"#);
                }
                if request.method == "DELETE" && request.path.contains("/containers/retry") {
                    return if deletes.fetch_add(1, Ordering::SeqCst) == 0 {
                        Response::new(500, r#"{"message":"temporary Docker failure"}"#)
                    } else {
                        Response::new(204, "")
                    };
                }
                if request.method == "DELETE" && request.path.contains("/networks/") {
                    networks.fetch_add(1, Ordering::SeqCst);
                    return Response::new(204, "");
                }
                panic!("unexpected request {} {}", request.method, request.path);
            }
        }
    })
    .await;
    let network = NetworkLease::acquire("retry-network", docker.client.clone())
        .await
        .unwrap()
        .unwrap();
    let resource = ContainerResource::new(
        "retry".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        vec![Arc::new(network)],
    );
    assert!(resource.remove().await.is_err());
    assert!(resource.container_present());
    assert_eq!(
        networks.load(Ordering::SeqCst),
        0,
        "failed removal must retain dependencies"
    );
    resource.remove().await.unwrap();
    assert!(resource.ownership_released());
    assert_eq!(deletes.load(Ordering::SeqCst), 2);
    assert_eq!(networks.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn cancelling_rm_waiter_does_not_cancel_owned_cleanup() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use tokio::sync::Notify;

    use crate::{core::network::NetworkLease, ContainerAsync};

    // Cover cancellation both before Docker confirms removal and while network
    // deletion is pending after the container has already gone.
    for after_confirmation in [false, true] {
        let container_started = Arc::new(Notify::new());
        let release_container = Arc::new(Notify::new());
        let network_started = Arc::new(Notify::new());
        let release_network = Arc::new(Notify::new());
        let deletes = Arc::new(AtomicUsize::new(0));
        let network_deletes = Arc::new(AtomicUsize::new(0));
        let docker = TestDocker::new({
            let container_started = container_started.clone();
            let release_container = release_container.clone();
            let network_started = network_started.clone();
            let release_network = release_network.clone();
            let deletes = deletes.clone();
            let network_deletes = network_deletes.clone();
            move |request| {
                let container_started = container_started.clone();
                let release_container = release_container.clone();
                let network_started = network_started.clone();
                let release_network = release_network.clone();
                let deletes = deletes.clone();
                let network_deletes = network_deletes.clone();
                async move {
                    if request.method == "GET" && request.path.ends_with("/networks") {
                        return Response::new(200, "[]");
                    }
                    if request.path.ends_with("/networks/create") {
                        return Response::new(201, r#"{"Id":"cancel-network-id","Warning":""}"#);
                    }
                    if request.method == "DELETE" && request.path.contains("/containers/") {
                        deletes.fetch_add(1, Ordering::SeqCst);
                        container_started.notify_one();
                        release_container.notified().await;
                        return Response::new(204, "");
                    }
                    if request.method == "DELETE" && request.path.contains("/networks/") {
                        network_deletes.fetch_add(1, Ordering::SeqCst);
                        network_started.notify_one();
                        release_network.notified().await;
                        return Response::new(204, "");
                    }
                    panic!("unexpected request {}", request.path);
                }
            }
        })
        .await;
        let network = NetworkLease::acquire("cancel-network", docker.client.clone())
            .await
            .unwrap()
            .unwrap();
        let resource = ContainerResource::new(
            "cancel".to_owned(),
            docker.client.clone(),
            CleanupPolicy::Persistent,
            vec![Arc::new(network)],
        );
        let container = ContainerAsync::construct(
            resource.clone(),
            GenericImage::new("unused", "unused").into(),
            #[cfg(feature = "host-port-exposure")]
            None,
        );
        let waiter = tokio::spawn(container.rm());
        tokio::time::timeout(Duration::from_secs(5), container_started.notified())
            .await
            .unwrap();
        if after_confirmation {
            release_container.notify_one();
            tokio::time::timeout(Duration::from_secs(5), network_started.notified())
                .await
                .unwrap();
            assert!(
                !resource.container_present(),
                "confirmed removal must reconcile ownership before any network await"
            );
        }
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        if !after_confirmation {
            release_container.notify_one();
            tokio::time::timeout(Duration::from_secs(5), network_started.notified())
                .await
                .unwrap();
        }
        assert!(
            resource.operation.try_lock().is_err(),
            "the original worker must still own cleanup after its waiter is cancelled"
        );
        release_network.notify_one();
        // This guard spans the original worker's complete resource cleanup.
        // Do not start another removal that could hide cancellation of the first.
        drop(
            tokio::time::timeout(Duration::from_secs(5), resource.operation.lock())
                .await
                .unwrap(),
        );
        assert_eq!(deletes.load(Ordering::SeqCst), 1);
        assert_eq!(network_deletes.load(Ordering::SeqCst), 1);
        assert!(resource.ownership_released());
    }
}

#[tokio::test]
async fn explicit_rm_preserves_docker_errors_drop_retry_and_borrowed_images() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{
        core::{ImageSelection, WaitFor},
        ContainerAsync,
    };

    struct BorrowedImage<'a>(&'a str);
    impl Image for BorrowedImage<'_> {
        fn name(&self) -> &str {
            self.0
        }
        fn image_selection(&self) -> ImageSelection {
            ImageSelection::from_tag("unused")
        }
        fn ready_conditions(&self) -> Vec<WaitFor> {
            vec![]
        }
    }
    let attempts = Arc::new(AtomicUsize::new(0));
    let docker = TestDocker::new({
        let attempts = attempts.clone();
        move |request| {
            let attempts = attempts.clone();
            async move {
                assert_eq!(request.method, "DELETE");
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Response::new(500, r#"{"message":"temporary failure"}"#)
                } else {
                    Response::new(204, "")
                }
            }
        }
    })
    .await;
    let name = "borrowed".to_owned();
    let resource = ContainerResource::new(
        "typed-error".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        Vec::new(),
    );
    let container = ContainerAsync::construct(
        resource.clone(),
        BorrowedImage(&name).into(),
        #[cfg(feature = "host-port-exposure")]
        None,
    );
    let error = container.rm().await.unwrap_err();
    assert!(matches!(
        error,
        TestcontainersError::Client(ClientError::RemoveContainer(
            bollard::errors::Error::DockerResponseServerError {
                status_code: 500,
                ..
            }
        ))
    ));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(resource.ownership_released());
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn a_removed_resource_cannot_be_acquired_again() {
    let docker = TestDocker::new(|request| async move {
        assert_eq!(request.method, "DELETE");
        Response::new(204, "")
    })
    .await;
    let resource = ContainerResource::new(
        "removed".to_owned(),
        docker.client.clone(),
        CleanupPolicy::Persistent,
        vec![],
    );
    resource.remove().await.unwrap();
    assert!(resource.acquire().await.is_err());
}

#[tokio::test]
async fn the_connected_endpoint_does_not_follow_later_config_resolution() {
    use crate::core::env::Config;
    let docker =
        TestDocker::new(|request| async move { panic!("unexpected {}", request.path) }).await;
    let endpoint = docker.client.endpoint().to_owned();
    let mut client = Client::new_with_config(Config::for_test(endpoint.clone()))
        .await
        .unwrap();
    client.config = Config::for_test("tcp://different.invalid:1234".to_owned());
    assert_eq!(client.endpoint(), endpoint);
    assert_eq!(
        client.docker_hostname().await.unwrap().to_string(),
        "127.0.0.1"
    );
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn log_draining_stop_waits_for_an_active_reuse_acquisition() {
    use tokio::sync::Notify;

    use crate::{core::logs::LogFrame, ContainerAsync, ImageExt};
    let stopping = Arc::new(Notify::new());
    let docker = TestDocker::new({
        let stopping = stopping.clone();
        move |request| {
            let stopping = stopping.clone();
            async move {
                if request.path.contains("/stop?") {
                    stopping.notify_one();
                }
                Response::new(if request.method == "GET" { 200 } else { 204 }, "")
            }
        }
    })
    .await;
    let resource = ContainerResource::new(
        "ordered-stop".into(),
        docker.client.clone(),
        CleanupPolicy::Persistent,
        vec![],
    );
    let container = ContainerAsync::construct(
        resource.clone(),
        GenericImage::new("unused", "tag").with_log_consumer(|_: &LogFrame| {}),
        #[cfg(feature = "host-port-exposure")]
        None,
    );
    let acquisition = resource.acquire().await.unwrap();
    let removal = tokio::spawn(container.rm());
    let stopped_early =
        tokio::time::timeout(std::time::Duration::from_millis(100), stopping.notified())
            .await
            .is_ok();
    drop(acquisition);
    tokio::time::timeout(std::time::Duration::from_secs(5), removal)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        !stopped_early,
        "STOP must be ordered with acquisition, including log draining"
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), stopping.notified())
        .await
        .expect("STOP must occur once acquisition ends");
}

#[tokio::test]
async fn ambiguous_removal_releases_networks_only_after_confirmed_absence() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for inspect_status in [404, 200, 500] {
        for interrupt in [false, true] {
            let delete_targets = Arc::new(Mutex::new(Vec::new()));
            let inspections = Arc::new(AtomicUsize::new(0));
            let network_deletes = Arc::new(AtomicUsize::new(0));
            let docker = TestDocker::new({
                let delete_targets = delete_targets.clone();
                let inspections = inspections.clone();
                let network_deletes = network_deletes.clone();
                move |request| {
                    let delete_targets = delete_targets.clone();
                    let inspections = inspections.clone();
                    let network_deletes = network_deletes.clone();
                    async move {
                        if request.method == "GET" && request.path.ends_with("/networks") {
                            return Response::new(200, "[]");
                        }
                        if request.path.ends_with("/networks/create") {
                            return Response::new(
                                201,
                                r#"{"Id":"ambiguous-network-id","Warning":""}"#,
                            );
                        }
                        if request.method == "DELETE" && request.path.contains("/containers/") {
                            delete_targets.lock().unwrap().push(request.path);
                            return Response::disconnect();
                        }
                        if request.method == "GET" && request.path.contains("/containers/") {
                            assert!(request
                                .path
                                .ends_with("/containers/exact-container-id/json"));
                            inspections.fetch_add(1, Ordering::SeqCst);
                            return Response::new(
                                inspect_status,
                                if inspect_status == 200 {
                                    r#"{"Id":"exact-container-id"}"#
                                } else {
                                    r#"{"message":"inspection failed"}"#
                                },
                            );
                        }
                        if request.method == "DELETE" && request.path.contains("/networks/") {
                            network_deletes.fetch_add(1, Ordering::SeqCst);
                            return Response::new(204, "");
                        }
                        panic!("unexpected request {} {}", request.method, request.path);
                    }
                }
            })
            .await;
            let network = NetworkLease::acquire("ambiguous-network", docker.client.clone())
                .await
                .unwrap()
                .unwrap();
            let resource = ContainerResource::new(
                "exact-container-id".to_owned(),
                docker.client.clone(),
                CleanupPolicy::OnDrop,
                vec![Arc::new(network)],
            );
            let result = if interrupt {
                resource.try_remove().await.map(|_| ())
            } else {
                resource.remove().await
            };
            let delete_targets = delete_targets.lock().unwrap();
            assert_eq!(delete_targets.len(), 1);
            assert!(delete_targets[0]
                .split('?')
                .next()
                .unwrap()
                .ends_with("/containers/exact-container-id"));
            assert_eq!(inspections.load(Ordering::SeqCst), 1);
            assert_eq!(result.is_ok(), inspect_status == 404);
            if let Err(error) = result {
                assert!(matches!(error, ClientError::RemoveContainer(_)));
            }
            assert_eq!(resource.ownership_released(), inspect_status == 404);
            assert_eq!(
                network_deletes.load(Ordering::SeqCst),
                usize::from(inspect_status == 404)
            );
        }
    }
}
