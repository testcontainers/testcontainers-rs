#![cfg(all(unix, feature = "watchdog"))]

use std::{
    collections::HashMap,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bollard::query_parameters::{ListContainersOptionsBuilder, RemoveContainerOptionsBuilder};
use testcontainers::{
    core::{client::docker_client_instance, Mount, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const LABEL_KEY: &str = "watchdog-test";
const LABEL_ENV: &str = "WATCHDOG_TEST_LABEL";
const COUNT_ENV: &str = "WATCHDOG_TEST_COUNT";
const MOUNT_ENV: &str = "WATCHDOG_TEST_MOUNT";
const SIGINT: i32 = 2;
const STARTUP_LIMIT: Duration = Duration::from_secs(120);
const EXIT_LIMIT: Duration = Duration::from_secs(20);

/// Holds the requested containers until a signal ends the process, when re-executed by the tests below.
#[tokio::test]
#[ignore = "re-executed by the other tests in this file"]
async fn watchdog_child() {
    let label = std::env::var(LABEL_ENV).expect("label");
    let count: usize = std::env::var(COUNT_ENV)
        .expect("count")
        .parse()
        .expect("count is a number");
    let mount = std::env::var(MOUNT_ENV).ok();

    let mut containers = Vec::with_capacity(count);
    for _ in 0..count {
        let request = match &mount {
            // PID 1 has no TERM handler, so `docker stop` waits for its timeout.
            None => GenericImage::new("alpine", "3").with_cmd(["sleep", "3600"]),
            Some(dir) => GenericImage::new("alpine", "3")
                .with_wait_for(WaitFor::message_on_stdout("ready"))
                .with_cmd([
                    "sh",
                    "-c",
                    "trap 'echo graceful > /out/stopped; exit 0' TERM; echo ready; while :; do sleep 0.1; done",
                ])
                .with_mount(Mount::bind_mount(dir.as_str(), "/out")),
        };
        containers.push(
            request
                .with_label(LABEL_KEY, label.as_str())
                .start()
                .await
                .expect("container starts"),
        );
    }

    println!("READY {label}");
    std::future::pending::<()>().await;
}

struct Interrupted {
    status: ExitStatus,
    elapsed: Duration,
    leftover: Vec<String>,
}

async fn spawn_child(label: &str, count: usize, mount: Option<&Path>) -> Child {
    let mut command = Command::new(std::env::current_exe().expect("test binary path"));
    command
        .args(["watchdog_child", "--exact", "--ignored", "--nocapture"])
        .env(LABEL_ENV, label)
        .env(COUNT_ENV, count.to_string())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = mount {
        command.env(MOUNT_ENV, dir);
    }
    let mut child = command.spawn().expect("child starts");

    let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let ready = format!("READY {label}");
    tokio::time::timeout(STARTUP_LIMIT, async {
        while let Some(line) = lines.next_line().await.expect("child stdout") {
            if line == ready {
                return;
            }
        }
        panic!("child exited before starting its containers");
    })
    .await
    .expect("child starts its containers in time");

    assert_eq!(
        labelled(label).await.len(),
        count,
        "every container is found by its label"
    );
    child
}

fn interrupt(child: &Child) {
    let pid = child.id().expect("child is running").to_string();
    let status = std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .expect("kill runs");
    assert!(status.success(), "kill -INT {pid} failed");
}

async fn wait_and_collect(mut child: Child, label: &str, started: Instant) -> Interrupted {
    let status = match tokio::time::timeout(EXIT_LIMIT, child.wait()).await {
        Ok(status) => status.expect("child wait"),
        Err(_) => {
            child.kill().await.expect("kill child");
            remove_labelled(label).await;
            panic!("child still running {EXIT_LIMIT:?} after the first interrupt");
        }
    };
    let elapsed = started.elapsed();
    let leftover = remove_labelled(label).await;
    Interrupted {
        status,
        elapsed,
        leftover,
    }
}

async fn labelled(label: &str) -> Vec<String> {
    let docker = docker_client_instance().await.expect("docker client");
    let filters = HashMap::from([("label".to_string(), vec![format!("{LABEL_KEY}={label}")])]);
    docker
        .list_containers(Some(
            ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
        .await
        .expect("list containers")
        .into_iter()
        .filter_map(|summary| summary.id)
        .collect()
}

/// Force-removes the containers carrying `label` and returns their ids.
async fn remove_labelled(label: &str) -> Vec<String> {
    let docker = docker_client_instance().await.expect("docker client");
    let ids = labelled(label).await;
    for id in &ids {
        let _ = docker
            .remove_container(
                id,
                Some(
                    RemoveContainerOptionsBuilder::new()
                        .force(true)
                        .v(true)
                        .build(),
                ),
            )
            .await;
    }
    ids
}

fn unique_label(test: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    format!(
        "{test}-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[tokio::test]
async fn interrupt_removes_every_container_within_grace() {
    let label = unique_label("grace");
    let child = spawn_child(&label, 3, None).await;

    let started = Instant::now();
    interrupt(&child);
    let outcome = wait_and_collect(child, &label, started).await;

    assert_eq!(outcome.status.signal(), Some(SIGINT));
    assert!(
        outcome.elapsed < Duration::from_secs(8),
        "cleanup took {:?}",
        outcome.elapsed
    );
    assert_eq!(outcome.leftover, Vec::<String>::new());
}

#[tokio::test]
async fn second_interrupt_forces_removal() {
    let label = unique_label("second");
    let child = spawn_child(&label, 1, None).await;

    let started = Instant::now();
    interrupt(&child);
    tokio::time::sleep(Duration::from_secs(1)).await;
    interrupt(&child);
    let outcome = wait_and_collect(child, &label, started).await;

    assert_eq!(outcome.status.signal(), Some(SIGINT));
    assert!(
        outcome.elapsed < Duration::from_secs(3),
        "cleanup took {:?}",
        outcome.elapsed
    );
    assert_eq!(outcome.leftover, Vec::<String>::new());
}

#[tokio::test]
async fn interrupt_stops_containers_gracefully() {
    let label = unique_label("graceful");
    let dir = tempfile::tempdir().expect("temp dir");
    let child = spawn_child(&label, 1, Some(dir.path())).await;

    let started = Instant::now();
    interrupt(&child);
    let outcome = wait_and_collect(child, &label, started).await;

    assert_eq!(outcome.status.signal(), Some(SIGINT));
    assert_eq!(outcome.leftover, Vec::<String>::new());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("stopped")).expect("TERM trap ran"),
        "graceful\n"
    );
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
#[ignore = "re-executed by the cleanup policy test"]
async fn cleanup_policy_child() {
    use testcontainers::ReuseDirective;

    let label = std::env::var(LABEL_ENV).expect("label");
    let shared = format!("{label}-shared");
    let session = format!("{label}-session");
    let ordinary_network = format!("{label}-ordinary");
    let ordinary = GenericImage::new("alpine", "3.22")
        .with_cmd(["sleep", "120"])
        .with_network(&shared)
        .add_network(&ordinary_network)
        .with_label(LABEL_KEY, &label)
        .start()
        .await
        .expect("ordinary container starts");
    let mut kept = Vec::new();
    for (directive, network) in [
        (ReuseDirective::Always, &shared),
        (ReuseDirective::CurrentSession, &session),
    ] {
        let request = || {
            GenericImage::new("alpine", "3.22")
                .with_cmd(["sleep", "120"])
                .with_network(network)
                .with_label(LABEL_KEY, &label)
                .with_label("cleanup-policy", directive.to_string())
                .with_reuse(directive)
        };
        let first = request().start().await.expect("reusable container starts");
        first.stop().await.expect("reusable container stops");
        drop(first);
        // Exercise the existing-container path as well as initial startup.
        let acquired = request()
            .start()
            .await
            .expect("existing container restarts");
        acquired
            .stop()
            .await
            .expect("existing container stops again");
        kept.push(acquired);
    }
    // CurrentSession must stay registered even without a surviving handle.
    let _kept = if std::env::var("WATCHDOG_KEEP_HANDLES").as_deref() == Ok("true") {
        Some(kept)
    } else {
        drop(kept);
        None
    };
    let _ordinary = if std::env::var("TESTCONTAINERS_COMMAND").as_deref() == Ok("keep") {
        // Explicit removal must still work when automatic cleanup is disabled.
        ordinary.rm().await.expect("explicit rm overrides keep");
        None
    } else {
        Some(ordinary)
    };
    println!("READY {label}");
    std::future::pending::<()>().await;
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn interrupt_preserves_always_and_its_network_but_removes_current_session() {
    check_interrupt_policy(false, false).await;
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn keep_preserves_both_reuse_scopes_on_interrupt_but_allows_explicit_rm() {
    check_interrupt_policy(true, false).await;
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn interrupt_cleans_session_networks_even_when_handles_are_alive() {
    check_interrupt_policy(false, true).await;
}

#[cfg(feature = "reusable-containers")]
async fn check_interrupt_policy(keep: bool, keep_handles: bool) {
    let label = unique_label("tc-policy");
    let mut child = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "cleanup_policy_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(LABEL_ENV, &label)
        .env("WATCHDOG_KEEP_HANDLES", keep_handles.to_string())
        .env(
            "TESTCONTAINERS_COMMAND",
            if keep { "keep" } else { "remove" },
        )
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("child starts");
    use futures::FutureExt;
    let result = std::panic::AssertUnwindSafe(async {
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        tokio::time::timeout(STARTUP_LIMIT, async {
            while let Some(line) = lines.next_line().await.expect("child stdout") {
                if line == format!("READY {label}") {
                    return;
                }
            }
            panic!("child exited before becoming ready");
        })
        .await
        .expect("child becomes ready");
        let docker = docker_client_instance().await.expect("Docker");
        interrupt(&child);
        let status = tokio::time::timeout(EXIT_LIMIT, child.wait())
            .await
            .expect("child exits after interrupt")
            .expect("exit status");
        let leftovers = labelled(&label).await;
        let mut policies = Vec::new();
        let mut can_restart = true;
        for id in &leftovers {
            let inspected = docker
                .inspect_container(id, None)
                .await
                .expect("inspect leftover");
            policies.push(
                inspected
                    .config
                    .and_then(|config| config.labels)
                    .and_then(|labels| labels.get("cleanup-policy").cloned()),
            );
            can_restart &= docker.start_container(id, None).await.is_ok();
        }
        let shared = format!("{label}-shared");
        let session = format!("{label}-session");
        let shared_preserved = docker.inspect_network(&shared, None).await.is_ok();
        let session_result = docker.inspect_network(&session, None).await;
        let ordinary_network = format!("{label}-ordinary");
        let ordinary_result = docker.inspect_network(&ordinary_network, None).await;
        for result in [session_result, ordinary_result] {
            if keep {
                assert!(result.is_ok(), "keep must preserve the network: {result:?}");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(bollard::errors::Error::DockerResponseServerError {
                            status_code: 404,
                            ..
                        })
                    ),
                    "remove must confirm network absence: {result:?}"
                );
            }
        }
        assert_eq!(status.signal(), Some(SIGINT));
        policies.sort();
        let expected = if keep {
            vec![
                Some("always".to_owned()),
                Some("current-session".to_owned()),
            ]
        } else {
            vec![Some("always".to_owned())]
        };
        assert_eq!(policies, expected);
        assert!(shared_preserved);
        assert!(
            can_restart,
            "preserved container must still have its network"
        );
    })
    .catch_unwind()
    .await;
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
    let _ = child.wait().await;
    let docker = docker_client_instance().await.expect("Docker for teardown");
    let ordinary_network = format!("{label}-ordinary");
    let shared = format!("{label}-shared");
    let session = format!("{label}-session");
    remove_labelled(&label).await;
    let _ = docker.remove_network(&ordinary_network).await;
    let _ = docker.remove_network(&shared).await;
    let _ = docker.remove_network(&session).await;

    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}
