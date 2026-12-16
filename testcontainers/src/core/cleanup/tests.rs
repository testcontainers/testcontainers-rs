use super::*;
use crate::GenericImage;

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

#[cfg(all(feature = "watchdog", feature = "reusable-containers"))]
#[tokio::test]
async fn startup_commit_and_interrupt_have_one_order() {
    use crate::core::client::test_server::TestDocker;

    let docker =
        TestDocker::new(
            |request| async move { panic!("unexpected Docker request {}", request.path) },
        )
        .await;
    let resource = |id: &str, policy| {
        Arc::new(ContainerResource {
            key: ContainerKey {
                docker_host: "isolated".to_owned(),
                id: id.to_owned(),
            },
            client: docker.client.clone(),
            policy,
            removal: tokio::sync::Mutex::new(RemovalState::Pending),
        })
    };
    let insert = |registry: &mut ContainerRegistry, resource: Arc<ContainerResource>| {
        registry.containers.insert(
            resource.key.clone(),
            RegisteredContainer {
                resource,
                startup: StartupState::Starting,
                networks: Vec::new(),
            },
        );
    };
    let mut committed = ContainerRegistry::default();
    let persistent = resource("persistent", CleanupPolicy::Persistent);
    insert(&mut committed, persistent.clone());
    committed.finish_startup(&persistent).unwrap();
    assert!(
        committed.begin_shutdown().is_empty(),
        "committed Always must survive"
    );
    assert!(
        committed.ensure_running().is_err(),
        "new starts must be rejected"
    );

    let mut interrupted = ContainerRegistry::default();
    insert(&mut interrupted, persistent.clone());
    let selected = interrupted.begin_shutdown();
    assert_eq!(selected.len(), 1);
    assert!(
        interrupted.finish_startup(&persistent).is_err(),
        "selected startup must not subsequently report success"
    );

    let mut mixed = ContainerRegistry::default();
    for (id, policy) in [
        ("ordinary", CleanupPolicy::OnDrop),
        ("session", CleanupPolicy::OnInterrupt),
        ("persistent", CleanupPolicy::Persistent),
        ("kept", CleanupPolicy::Keep),
    ] {
        let container = resource(id, policy);
        insert(&mut mixed, container.clone());
        if policy != CleanupPolicy::Keep {
            mixed.finish_startup(&container).unwrap();
        }
    }
    let mut selected: Vec<_> = mixed
        .begin_shutdown()
        .iter()
        .map(|resource| resource.id().to_owned())
        .collect();
    selected.sort();
    assert_eq!(selected, ["ordinary", "session"]);
}

#[tokio::test]
async fn failed_removal_preserves_ownership_and_can_be_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::core::{
        client::test_server::{Response, TestDocker},
        network::NetworkLease,
    };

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
    let resource = ContainerResource::created(
        "retry".to_owned(),
        docker.client.clone(),
        CleanupPolicy::OnDrop,
        vec![network],
    );
    assert!(resource.remove().await.is_err());
    assert!(ContainerRegistry::lock()
        .containers
        .contains_key(&resource.key));
    assert_eq!(
        networks.load(Ordering::SeqCst),
        0,
        "failed removal must retain dependencies"
    );
    resource.remove().await.unwrap();
    assert!(!ContainerRegistry::lock()
        .containers
        .contains_key(&resource.key));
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

    use crate::{
        core::{
            client::test_server::{Response, TestDocker},
            network::NetworkLease,
        },
        ContainerAsync,
    };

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
        let resource = ContainerResource::created(
            "cancel".to_owned(),
            docker.client.clone(),
            CleanupPolicy::Persistent,
            vec![network],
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
                !ContainerRegistry::lock()
                    .containers
                    .contains_key(&resource.key),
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
        release_network.notify_one();
        tokio::time::timeout(Duration::from_secs(5), resource.remove())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(deletes.load(Ordering::SeqCst), 1);
        assert_eq!(network_deletes.load(Ordering::SeqCst), 1);
        assert!(!ContainerRegistry::lock()
            .containers
            .contains_key(&resource.key));
    }
}

#[tokio::test]
async fn explicit_rm_preserves_docker_errors_drop_retry_and_borrowed_images() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{
        core::{
            client::test_server::{Response, TestDocker},
            ImageSelection, WaitFor,
        },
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
    let resource = ContainerResource::created(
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
    assert!(!ContainerRegistry::lock()
        .containers
        .contains_key(&resource.key));
}

#[cfg(all(feature = "watchdog", feature = "reusable-containers"))]
#[test]
fn interrupt_during_real_startup_rejects_success_and_releases_dependencies() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env("TESTCONTAINERS_COMMAND", "remove")
        .args([
            "core::cleanup::tests::interrupted_startup_child",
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
    impl Image for PausedImage {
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
        async fn exec_after_start_async(&self, _state: ContainerState) -> Result<Vec<ExecCommand>> {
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
    let selected = ContainerResource::begin_shutdown();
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
    assert!(GenericImage::new("must-not-be-created", "unused")
        .start()
        .await
        .is_err());
}
