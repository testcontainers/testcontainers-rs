//! Fault injection through the public runner, with an isolated client per child.
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use testcontainers::{
    core::client::ClientError, runners::AsyncRunner, GenericImage, ImageExt, TestcontainersError,
};

#[path = "support/docker_api.rs"]
mod docker_api;
use docker_api::{DockerApiServer, Response};

#[tokio::test]
async fn network_failure_is_reported_without_repeating_container_deletion() {
    let container_deletes = Arc::new(AtomicUsize::new(0));
    let network_deletes = Arc::new(AtomicUsize::new(0));
    let server = DockerApiServer::new({
        let containers = container_deletes.clone();
        let networks = network_deletes.clone();
        move |request| {
            let containers = containers.clone();
            let networks = networks.clone();
            async move {
                if let Some(response) = startup_response(&request) {
                    return response;
                }
                if request.method == "DELETE" && request.path.contains("/containers/") {
                    containers.fetch_add(1, Ordering::SeqCst);
                    return Response::new(204, "");
                }
                if request.method == "DELETE" && request.path.contains("/networks/") {
                    return if networks.fetch_add(1, Ordering::SeqCst) == 0 {
                        Response::new(500, r#"{"message":"transient network failure"}"#)
                    } else {
                        Response::new(204, "")
                    };
                }
                panic!("unexpected request {} {}", request.method, request.path);
            }
        }
    })
    .await;
    let mut child = fixture_command(&server.endpoint, "cleanup_failure_child");
    let output = tokio::time::timeout(Duration::from_secs(30), child.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(container_deletes.load(Ordering::SeqCst), 1);
    assert_eq!(network_deletes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
#[ignore = "re-executed with a controlled Docker endpoint"]
async fn cleanup_failure_child() {
    let container = GenericImage::new("unused", "tag")
        .with_network("fixture-network")
        .start()
        .await
        .unwrap();
    let error = container.rm().await.unwrap_err();
    assert!(matches!(
        error,
        TestcontainersError::Client(ClientError::RemoveNetwork(
            testcontainers::bollard::errors::Error::DockerResponseServerError {
                status_code: 500,
                ..
            }
        ))
    ));
}

fn startup_response(request: &docker_api::Request) -> Option<Response> {
    if request.method == "GET" && request.path.ends_with("/networks") {
        return Some(Response::new(200, "[]"));
    }
    if request.path.ends_with("/networks/create") {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["Name"], "fixture-network");
        return Some(Response::new(
            201,
            r#"{"Id":"fixture-network-id","Warning":""}"#,
        ));
    }
    if request.path.contains("/containers/create") {
        return Some(Response::new(
            201,
            r#"{"Id":"fixture-container","Warnings":[]}"#,
        ));
    }
    if request.path.ends_with("/start") || request.path.contains("/stop?") {
        return Some(Response::new(204, ""));
    }
    if request.path.contains("/containers/fixture-container/json") {
        return Some(Response::new(
            200,
            r#"{"Id":"fixture-container","State":{"Running":true,"Status":"running"},"HostConfig":{"NetworkMode":"fixture-network"},"NetworkSettings":{"Ports":{},"Networks":{"fixture-network":{"IPAddress":"172.18.0.2"}}},"Config":{"Image":"unused:tag"}}"#,
        ));
    }
    None
}

fn fixture_command(endpoint: &str, helper: &str) -> tokio::process::Command {
    // The child must not inherit tc.host from the developer's properties file.
    // A unique, already-removed temporary path provides an empty home lookup;
    // no child writes files there or needs to retain the directory.
    let isolated_config = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    #[cfg(unix)]
    child.env("HOME", isolated_config.path());
    #[cfg(windows)]
    child.env("USERPROFILE", isolated_config.path());
    child
        .args([helper, "--exact", "--ignored", "--nocapture"])
        .env("DOCKER_HOST", endpoint)
        .env("TESTCONTAINERS_COMMAND", "remove")
        .env_remove("DOCKER_TLS_VERIFY")
        .env_remove("DOCKER_CERT_PATH")
        .kill_on_drop(true);
    child
}

#[cfg(all(unix, feature = "watchdog"))]
async fn interrupt(child: &tokio::process::Child) {
    let status = tokio::process::Command::new("kill")
        .args(["-INT", &child.id().unwrap().to_string()])
        .status()
        .await
        .unwrap();
    assert!(status.success());
}

#[cfg(all(unix, feature = "watchdog"))]
#[tokio::test]
async fn second_interrupt_bounds_shutdown_even_if_network_delete_never_answers() {
    use std::{os::unix::process::ExitStatusExt, process::Stdio};

    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        sync::Notify,
    };
    let deleting = Arc::new(Notify::new());
    let server = DockerApiServer::new({
        let deleting = deleting.clone();
        move |request| {
            let deleting = deleting.clone();
            async move {
                if let Some(response) = startup_response(&request) {
                    return response;
                }
                if request.path.contains("/networks/") {
                    deleting.notify_one();
                    return std::future::pending().await;
                }
                Response::new(204, "")
            }
        }
    })
    .await;
    let mut child = fixture_command(&server.endpoint, "watchdog_shutdown_child")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line == "READY" {
                return;
            }
        }
        panic!("child exited before startup");
    })
    .await
    .unwrap();
    interrupt(&child).await;
    tokio::time::timeout(Duration::from_secs(5), deleting.notified())
        .await
        .unwrap();
    interrupt(&child).await;
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("force cleanup must not wait indefinitely for a network")
        .unwrap();
    assert_eq!(status.signal(), Some(2));
}

#[cfg(all(unix, feature = "watchdog"))]
#[tokio::test]
#[ignore = "re-executed with a controlled Docker endpoint"]
async fn watchdog_shutdown_child() {
    let _container = GenericImage::new("unused", "tag")
        .with_network("fixture-network")
        .start()
        .await
        .unwrap();
    println!("READY");
    std::future::pending::<()>().await;
}

#[cfg(all(unix, feature = "watchdog"))]
#[tokio::test]
async fn first_create_is_tracked_and_shutdown_waits_for_its_late_id() {
    use std::os::unix::process::ExitStatusExt;

    use tokio::sync::{Notify, Semaphore};
    let creating = Arc::new(Notify::new());
    let deleting = Arc::new(Notify::new());
    let release_create = Arc::new(Semaphore::new(0));
    let release_delete = Arc::new(Semaphore::new(0));
    let server = DockerApiServer::new({
        let creating = creating.clone();
        let deleting = deleting.clone();
        let release_create = release_create.clone();
        let release_delete = release_delete.clone();
        move |request| {
            let creating = creating.clone();
            let deleting = deleting.clone();
            let release_create = release_create.clone();
            let release_delete = release_delete.clone();
            async move {
                if request.path.contains("/containers/create") {
                    creating.notify_one();
                    release_create.acquire().await.unwrap().forget();
                    return Response::new(201, r#"{"Id":"fixture-container","Warnings":[]}"#);
                }
                if request.method == "DELETE" && request.path.contains("/containers/") {
                    deleting.notify_one();
                    release_delete.acquire().await.unwrap().forget();
                    return Response::new(204, "");
                }
                if let Some(response) = startup_response(&request) {
                    return response;
                }
                Response::new(204, "")
            }
        }
    })
    .await;
    let mut child = fixture_command(&server.endpoint, "late_create_child")
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), creating.notified())
        .await
        .unwrap();
    interrupt(&child).await;
    // Before the first ID, the installed handler must keep admitted work alive.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(child.try_wait().unwrap().is_none());
    release_create.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), deleting.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "late rollback is part of shutdown"
    );
    release_delete.add_permits(8);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.signal(), Some(2));
}

#[cfg(all(unix, feature = "watchdog"))]
#[tokio::test]
#[ignore = "re-executed with a delayed create response"]
async fn late_create_child() {
    let result = GenericImage::new("unused", "tag")
        .with_network("fixture-network")
        .start()
        .await;
    assert!(result.is_err(), "shutdown won the startup ordering");
    std::future::pending::<()>().await;
}

#[tokio::test]
async fn keep_mode_drop_does_not_require_a_runtime_or_issue_deletion() {
    let deletes = Arc::new(AtomicUsize::new(0));
    let server = DockerApiServer::new({
        let deletes = deletes.clone();
        move |request| {
            let deletes = deletes.clone();
            async move {
                if let Some(response) = startup_response(&request) {
                    return response;
                }
                if request.method == "DELETE" {
                    deletes.fetch_add(1, Ordering::SeqCst);
                }
                Response::new(204, "")
            }
        }
    })
    .await;
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        fixture_command(&server.endpoint, "keep_drop_child")
            .env("TESTCONTAINERS_COMMAND", "keep")
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "re-executed in keep mode without an entered runtime at drop"]
fn keep_drop_child() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let container = runtime
        .block_on(
            GenericImage::new("unused", "tag")
                .with_network("fixture-network")
                .start(),
        )
        .unwrap();
    drop(runtime);
    drop(container);
}

#[tokio::test]
async fn failed_create_releases_prepared_networks() {
    let deletes = Arc::new(AtomicUsize::new(0));
    let server = DockerApiServer::new({
        let deletes = deletes.clone();
        move |request| {
            let deletes = deletes.clone();
            async move {
                if request.path.contains("/containers/create") {
                    return Response::new(500, r#"{"message":"create failed"}"#);
                }
                if request.method == "DELETE" && request.path.contains("/networks/") {
                    deletes.fetch_add(1, Ordering::SeqCst);
                    return Response::new(204, "");
                }
                startup_response(&request).expect("only network preparation requests are expected")
            }
        }
    })
    .await;
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        fixture_command(&server.endpoint, "failed_create_child").output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
#[ignore = "re-executed with a create failure"]
async fn failed_create_child() {
    let result = GenericImage::new("unused", "tag")
        .with_network("fixture-network")
        .start()
        .await;
    assert!(matches!(
        result,
        Err(TestcontainersError::Client(ClientError::CreateContainer(_)))
    ));
}

#[tokio::test]
async fn cancelled_create_releases_prepared_networks_before_receiving_an_id() {
    use std::process::Stdio;

    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        sync::Notify,
    };
    let creating = Arc::new(Notify::new());
    let deletes = Arc::new(AtomicUsize::new(0));
    let server = DockerApiServer::new({
        let creating = creating.clone();
        let deletes = deletes.clone();
        move |request| {
            let creating = creating.clone();
            let deletes = deletes.clone();
            async move {
                if request.path.contains("/containers/create") {
                    creating.notify_one();
                    return std::future::pending().await;
                }
                if request.method == "DELETE" && request.path.contains("/networks/") {
                    deletes.fetch_add(1, Ordering::SeqCst);
                    return Response::new(204, "");
                }
                startup_response(&request).expect("only network preparation requests are expected")
            }
        }
    })
    .await;
    let mut child = fixture_command(&server.endpoint, "cancelled_create_child")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), creating.notified())
        .await
        .unwrap();
    // The parent observed create: network ownership is already held by preparation.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"cancel\n")
        .await
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line == "CANCELLED" {
                return;
            }
        }
        panic!("child exited before cancellation completed");
    })
    .await
    .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
#[ignore = "re-executed with a pending create response"]
async fn cancelled_create_child() {
    let startup = tokio::spawn(async {
        GenericImage::new("unused", "tag")
            .with_network("fixture-network")
            .start()
            .await
    });
    // Read stdin without blocking this current-thread runtime. The parent sends
    // the cancellation instruction only after observing Docker's create request.
    let input = tokio::task::spawn_blocking(|| {
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        input
    })
    .await
    .unwrap();
    assert_eq!(input.trim(), "cancel");
    startup.abort();
    assert!(startup.await.unwrap_err().is_cancelled());
    println!("CANCELLED");
}

#[tokio::test]
async fn drop_does_not_wait_for_a_network_inspection_on_its_own_runtime() {
    use std::process::Stdio;

    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        sync::{Notify, Semaphore},
    };
    for rollback in [false, true] {
        let inspecting = Arc::new(Notify::new());
        let release = Arc::new(Semaphore::new(0));
        let created = Arc::new(AtomicUsize::new(0));
        let deleted_networks = Arc::new(AtomicUsize::new(0));
        let deleted_containers = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let server = DockerApiServer::new({
        let inspecting = inspecting.clone();
        let release = release.clone();
        let created = created.clone();
        let deleted_networks = deleted_networks.clone();
        let deleted_containers = deleted_containers.clone();
        move |request| {
            let inspecting = inspecting.clone();
            let release = release.clone();
            let created = created.clone();
            let deleted_networks = deleted_networks.clone();
        let deleted_containers = deleted_containers.clone();
            async move {
                if request.method == "GET" && request.path.contains("/networks/fixture-network-id") {
                    inspecting.notify_one();
                    release.acquire().await.unwrap().forget();
                    return Response::new(200, r#"{"Id":"fixture-network-id","Name":"fixture-network"}"#);
                }
                if request.path.contains("/containers/create") {
                    let id = created.fetch_add(1, Ordering::SeqCst);
                    return Response::new(201, serde_json::json!({"Id":format!("fixture-container-{id}"),"Warnings":[]}).to_string());
                }
                if request.path.contains("/containers/fixture-container-") && request.path.ends_with("/json") {
                    return Response::new(200, r#"{"State":{"Running":true,"Status":"running"},"HostConfig":{"NetworkMode":"fixture-network"},"NetworkSettings":{"Ports":{},"Networks":{"fixture-network":{"IPAddress":"172.18.0.2"}}},"Config":{"Image":"unused:tag"}}"#);
                }
                if request.method == "GET" && request.path.contains("/containers/") {
                    return Response::new(404, r#"{"message":"not created yet"}"#);
                }
                if request.method == "DELETE" {
                    for (id, count) in deleted_containers.iter().enumerate() {
                        if request.path.contains(&format!("/containers/fixture-container-{id}?")) {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    if request.path.contains("/networks/") {
                        deleted_networks.fetch_add(1, Ordering::SeqCst);
                    }
                    return Response::new(204, "");
                }
                startup_response(&request).unwrap_or_else(|| panic!("unexpected {} {}", request.method, request.path))
            }
        }
    }).await;
        let mut child = fixture_command(&server.endpoint, "drop_during_network_inspection_child")
            .env("ROLLBACK", rollback.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), inspecting.notified())
            .await
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"drop\n")
            .await
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let dropped = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line == "DROPPED" {
                    return;
                }
            }
            panic!("child exited before Drop completed");
        })
        .await;
        // Release the fixture even on failure; the child timeout remains bounded.
        release.add_permits(1);
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap();
        dropped.expect("Drop must return while another task holds the network gate");
        assert!(status.success());
        assert_eq!(deleted_networks.load(Ordering::SeqCst), 1);
        for count in deleted_containers.iter() {
            assert_eq!(
                count.load(Ordering::SeqCst),
                1,
                "both container IDs must be deleted"
            );
        }
    }
}

#[tokio::test]
#[ignore = "re-executed while a network inspection holds the acquisition gate"]
async fn drop_during_network_inspection_child() {
    use testcontainers::{
        core::{ContainerState, ExecCommand, ImageSelection, WaitFor},
        Image,
    };
    use tokio::sync::Notify;
    #[derive(Debug)]
    struct PausedImage(Arc<Notify>);
    impl Image for PausedImage {
        fn name(&self) -> &str {
            "unused"
        }
        fn image_selection(&self) -> ImageSelection {
            ImageSelection::from_tag("tag")
        }
        fn ready_conditions(&self) -> Vec<WaitFor> {
            vec![]
        }
        async fn exec_after_start_async(
            &self,
            _: ContainerState,
        ) -> testcontainers::core::error::Result<Vec<ExecCommand>> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let mut first = None;
    let mut startup = None;
    if std::env::var("ROLLBACK").unwrap() == "true" {
        let entered = Arc::new(Notify::new());
        let request = PausedImage(entered.clone()).with_network("fixture-network");
        #[cfg(feature = "reusable-containers")]
        let request = request.with_reuse(testcontainers::ReuseDirective::Always);
        startup = Some(tokio::spawn(request.start()));
        entered.notified().await;
    } else {
        first = Some(
            GenericImage::new("unused", "tag")
                .with_network("fixture-network")
                .start()
                .await
                .unwrap(),
        );
    }
    let second = tokio::spawn(async {
        GenericImage::new("unused", "tag")
            .with_network("fixture-network")
            .start()
            .await
            .unwrap()
    });
    let input = tokio::task::spawn_blocking(|| {
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        input
    })
    .await
    .unwrap();
    assert_eq!(input.trim(), "drop");
    if let Some(startup) = startup {
        startup.abort();
        assert!(startup.await.unwrap_err().is_cancelled());
    }
    drop(first);
    println!("DROPPED");
    second.await.unwrap().rm().await.unwrap();
}

#[tokio::test]
async fn failed_or_cancelled_connect_releases_only_unattempted_networks_when_removal_fails() {
    use std::{process::Stdio, sync::Mutex};

    use tokio::{io::AsyncWriteExt, sync::Notify};
    for (cancel, modifier) in [(false, false), (true, false), (false, true)] {
        let connecting = Arc::new(Notify::new());
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let server = DockerApiServer::new({
            let connecting = connecting.clone();
            let deleted = deleted.clone();
            move |request| {
                let connecting = connecting.clone();
                let deleted = deleted.clone();
                async move {
                    if request.path.ends_with("/networks") {
                        return Response::new(200, "[]");
                    }
                    if request.path.ends_with("/networks/create") {
                        let body: serde_json::Value =
                            serde_json::from_slice(&request.body).unwrap();
                        let id = if body["Name"] == "used-later" {
                            PROGRESSIVE_PRIMARY_ID.to_owned()
                        } else {
                            body["Name"].as_str().unwrap().to_owned()
                        };
                        return Response::new(
                            201,
                            serde_json::json!({"Id":id,"Warning":""}).to_string(),
                        );
                    }
                    if request.method == "GET" && request.path.contains(PROGRESSIVE_PRIMARY_ID) {
                        return Response::new(
                            200,
                            serde_json::json!({"Id":PROGRESSIVE_PRIMARY_ID,"Name":"used-later"})
                                .to_string(),
                        );
                    }
                    if request.path.contains("/containers/create") {
                        return Response::new(201, r#"{"Id":"fixture-container","Warnings":[]}"#);
                    }
                    if request.path.ends_with("/networks/attempted/connect") {
                        connecting.notify_one();
                        if cancel {
                            return std::future::pending().await;
                        }
                        return Response::new(500, r#"{"message":"connect failed"}"#);
                    }
                    if request.method == "DELETE" && request.path.contains("/containers/") {
                        return Response::new(500, r#"{"message":"container removal failed"}"#);
                    }
                    assert_eq!(request.method, "DELETE");
                    deleted
                        .lock()
                        .unwrap()
                        .push(request.path.rsplit('/').next().unwrap().to_owned());
                    Response::new(204, "")
                }
            }
        })
        .await;
        let mut child = fixture_command(&server.endpoint, "progressive_connect_child")
            .env("PROGRESSIVE_CANCEL", cancel.to_string())
            .env("PROGRESSIVE_MODIFIER", modifier.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), connecting.notified())
            .await
            .unwrap();
        if cancel {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"cancel\n")
                .await
                .unwrap();
        }
        let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            *deleted.lock().unwrap(),
            vec!["unused"],
            "primary and ambiguous attempted attachments must remain protected"
        );
    }
}

#[tokio::test]
#[ignore = "re-executed with a connect and removal failure"]
async fn progressive_connect_child() {
    let startup = async {
        let modifier = std::env::var("PROGRESSIVE_MODIFIER").unwrap() == "true";
        let names = if modifier {
            vec!["primary", "attempted", "used-later", "unused"]
        } else {
            vec!["primary", "attempted", "unused"]
        };
        let mut request = GenericImage::new("unused", "tag").with_networks(names);
        if modifier {
            request = request.with_host_config_modifier(|host| {
                host.network_mode = Some(PROGRESSIVE_PRIMARY_ID.to_owned())
            });
        }
        request.start().await
    };
    if std::env::var("PROGRESSIVE_CANCEL").unwrap() == "true" {
        let startup = tokio::spawn(startup);
        tokio::task::spawn_blocking(|| {
            let mut input = String::new();
            std::io::stdin().read_line(&mut input).unwrap();
            assert_eq!(input.trim(), "cancel");
        })
        .await
        .unwrap();
        startup.abort();
        assert!(startup.await.unwrap_err().is_cancelled());
    } else {
        assert!(matches!(
            startup.await,
            Err(TestcontainersError::Client(ClientError::ConnectNetwork(_)))
        ));
    }
}

const PROGRESSIVE_PRIMARY_ID: &str =
    "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
