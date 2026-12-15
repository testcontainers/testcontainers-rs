#![cfg(feature = "reusable-containers")]

use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::future::join_all;
use testcontainers::{
    core::{
        error::{Result as ContainerResult, WaitContainerError},
        CmdWaitFor, ContainerState, ExecCommand, ImageSelection, ReuseError, WaitFor,
    },
    runners::{AsyncBuilder, AsyncRunner},
    ContainerAsync, ContainerRequest, GenericBuildableImage, GenericImage, Image, ImageExt,
    ReuseDirective, TestcontainersError,
};
use tokio::sync::Notify;

const SCOPE_LABEL: &str = "org.testcontainers.test.reuse-identity";
const COMMAND: [&str; 3] = ["sh", "-c", "echo READY; exec sleep 300"];

fn scope() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "tc-reuse-identity-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn image(scope: &str) -> ContainerRequest<GenericImage> {
    GenericImage::new("alpine", "3.22")
        .with_wait_for(WaitFor::message_on_stdout("READY"))
        .with_cmd(COMMAND)
        .with_label(SCOPE_LABEL, scope)
        .with_reuse(ReuseDirective::Always)
}

async fn remove_all<I: Image>(containers: Vec<ContainerAsync<I>>) -> anyhow::Result<()> {
    let mut removed = HashSet::new();
    for container in containers {
        if removed.insert(container.id().to_owned()) {
            container.rm().await?;
        }
    }
    Ok(())
}

async fn assert_one_container<I: Image>(
    results: Vec<ContainerResult<ContainerAsync<I>>>,
) -> anyhow::Result<()> {
    let mut containers = Vec::new();
    let mut failures = Vec::new();
    for result in results {
        match result {
            Ok(container) => containers.push(container),
            Err(error) => failures.push(error.to_string()),
        }
    }
    let ids: HashSet<_> = containers
        .iter()
        .map(|container| container.id().to_owned())
        .collect();
    remove_all(containers).await?;
    assert!(failures.is_empty(), "parallel startup failed: {failures:?}");
    assert_eq!(ids.len(), 1, "matching requests must share one container");
    Ok(())
}

#[tokio::test]
async fn identical_unnamed_requests_reuse_one_container() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope).start().await?;
    let second = image(&scope).start().await?;
    let same = first.id() == second.id();
    remove_all(vec![first, second]).await?;
    assert!(same);
    Ok(())
}

#[tokio::test]
async fn different_images_are_not_reused() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope).start().await?;
    let second = GenericImage::new("busybox", "1.37.0")
        .with_wait_for(WaitFor::message_on_stdout("READY"))
        .with_cmd(COMMAND)
        .with_label(SCOPE_LABEL, scope)
        .with_reuse(ReuseDirective::Always)
        .start()
        .await?;
    let different = first.id() != second.id();
    remove_all(vec![first, second]).await?;
    assert!(different);
    Ok(())
}

#[tokio::test]
async fn different_environments_are_not_reused() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope).with_env_var("VALUE", "first").start().await?;
    let second = image(&scope)
        .with_env_var("VALUE", "second")
        .start()
        .await?;
    let different = first.id() != second.id();
    remove_all(vec![first, second]).await?;
    assert!(different);
    Ok(())
}

#[tokio::test]
async fn environment_insertion_order_does_not_change_identity() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope)
        .with_env_var("A", "one")
        .with_env_var("B", "two")
        .start()
        .await?;
    let second = image(&scope)
        .with_env_var("B", "two")
        .with_env_var("A", "one")
        .start()
        .await?;
    let same = first.id() == second.id();
    remove_all(vec![first, second]).await?;
    assert!(same);
    Ok(())
}

#[tokio::test]
async fn explicit_name_rejects_incompatible_configuration() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope)
        .with_container_name(&scope)
        .with_env_var("VALUE", "first")
        .start()
        .await?;
    let second = image(&scope)
        .with_container_name(&scope)
        .with_env_var("VALUE", "second")
        .start()
        .await;
    let rejected = match second {
        Ok(container) => {
            drop(container);
            false
        }
        Err(TestcontainersError::Reuse(ReuseError::Conflict { name })) => name == scope,
        Err(_) => false,
    };
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let running = docker
        .inspect_container(first.id(), None)
        .await?
        .state
        .and_then(|state| state.running);
    first.rm().await?;
    assert!(rejected, "an occupied name must not bypass config matching");
    assert_eq!(running, Some(true), "the existing container must survive");
    Ok(())
}

#[tokio::test]
async fn explicit_name_does_not_match_a_name_substring() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope)
        .with_container_name(format!("{scope}-other"))
        .start()
        .await?;
    let second = image(&scope).with_container_name(&scope).start().await?;
    let different = first.id() != second.id();
    remove_all(vec![first, second]).await?;
    assert!(different);
    Ok(())
}

#[tokio::test]
async fn parallel_unnamed_requests_create_one_container() -> anyhow::Result<()> {
    let scope = scope();
    let starts = (0..8).map(|_| image(&scope).start());
    assert_one_container(join_all(starts).await).await
}

#[tokio::test]
async fn parallel_current_session_requests_create_one_named_container() -> anyhow::Result<()> {
    let scope = scope();
    let starts = (0..8).map(|_| {
        image(&scope)
            .with_container_name(&scope)
            .with_reuse(ReuseDirective::CurrentSession)
            .start()
    });
    assert_one_container(join_all(starts).await).await
}

#[derive(Debug, Default)]
struct StartupHook {
    entered: Notify,
    release: Notify,
    calls: AtomicUsize,
    finished: AtomicBool,
}

#[derive(Debug, Clone)]
struct HookImage(Arc<StartupHook>);

impl Image for HookImage {
    fn name(&self) -> &str {
        "alpine"
    }

    fn image_selection(&self) -> ImageSelection {
        ImageSelection::from_tag("3.22")
    }

    fn ready_conditions(&self) -> Vec<WaitFor> {
        vec![WaitFor::message_on_stdout("READY")]
    }

    fn cmd(&self) -> impl IntoIterator<Item = impl Into<std::borrow::Cow<'_, str>>> {
        COMMAND
    }

    async fn exec_after_start_async(
        &self,
        _state: ContainerState,
    ) -> ContainerResult<Vec<ExecCommand>> {
        if self.0.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.0.entered.notify_one();
            self.0.release.notified().await;
        }
        self.0.finished.store(true, Ordering::SeqCst);
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn followers_wait_for_initial_hooks_and_do_not_repeat_them() -> anyhow::Result<()> {
    let scope = scope();
    let hook = Arc::new(StartupHook::default());
    let first = tokio::spawn(
        HookImage(hook.clone())
            .with_label(SCOPE_LABEL, &scope)
            .with_reuse(ReuseDirective::Always)
            .start(),
    );
    tokio::time::timeout(Duration::from_secs(20), hook.entered.notified()).await?;
    let mut second = tokio::spawn(
        HookImage(hook.clone())
            .with_label(SCOPE_LABEL, &scope)
            .with_reuse(ReuseDirective::Always)
            .start(),
    );
    let early_result = tokio::time::timeout(Duration::from_millis(100), &mut second)
        .await
        .ok();
    let waited = early_result.is_none();
    hook.release.notify_one();
    let first = first.await?;
    let second = match early_result {
        Some(result) => result?,
        None => second.await?,
    };
    assert_one_container(vec![first, second]).await?;
    assert!(waited, "a follower must not return during initial hooks");
    assert!(hook.finished.load(Ordering::SeqCst));
    assert_eq!(hook.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn borrower_readiness_timeout_does_not_remove_existing_container() -> anyhow::Result<()> {
    let scope = scope();
    let owner = image(&scope).start().await?;
    let result = GenericImage::new("alpine", "3.22")
        .with_wait_for(WaitFor::message_on_stdout("NEVER PRINTED"))
        .with_cmd(COMMAND)
        .with_label(SCOPE_LABEL, &scope)
        .with_reuse(ReuseDirective::Always)
        .with_startup_timeout(Duration::from_millis(100))
        .start()
        .await;
    let timed_out = match result {
        Err(TestcontainersError::WaitContainer(WaitContainerError::StartupTimeout)) => true,
        Err(error) => {
            owner.rm().await?;
            return Err(error.into());
        }
        Ok(container) => {
            drop(container);
            false
        }
    };
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let running = docker
        .inspect_container(owner.id(), None)
        .await?
        .state
        .and_then(|state| state.running);
    let next = image(&scope).start().await?;
    let still_reusable = next.id() == owner.id();
    remove_all(vec![owner, next]).await?;
    assert!(timed_out, "reuse must evaluate the request's readiness");
    assert_eq!(running, Some(true));
    assert!(
        still_reusable,
        "a borrower's timeout must not taint initialization"
    );
    Ok(())
}

#[tokio::test]
async fn copied_contents_are_uploaded_and_part_of_reuse_identity() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope)
        .with_copy_to("/tmp/config", b"one")
        .start()
        .await?;
    let same = image(&scope)
        .with_copy_to("/tmp/config", b"one")
        .start()
        .await?;
    let changed = image(&scope)
        .with_copy_to("/tmp/config", b"two")
        .start()
        .await?;
    let same_id = first.id() == same.id();
    let different_id = first.id() != changed.id();
    let first_contents = first.copy_file_from("/tmp/config", Vec::new()).await?;
    let changed_contents = changed.copy_file_from("/tmp/config", Vec::new()).await?;
    remove_all(vec![first, same, changed]).await?;
    assert!(same_id);
    assert!(different_id);
    assert_eq!(first_contents, b"one");
    assert_eq!(changed_contents, b"two");
    Ok(())
}

#[derive(Debug, Default)]
struct RestartHooks {
    before_ready: AtomicUsize,
    before_ready_entered: Notify,
    after_start: AtomicUsize,
    fail_after_start: AtomicBool,
    gate_ready: AtomicBool,
}

#[derive(Debug, Clone)]
struct RestartImage(Arc<RestartHooks>);

impl Image for RestartImage {
    fn name(&self) -> &str {
        "alpine"
    }

    fn image_selection(&self) -> ImageSelection {
        ImageSelection::from_tag("3.22")
    }

    fn ready_conditions(&self) -> Vec<WaitFor> {
        vec![WaitFor::message_on_stdout("READY")]
    }

    fn cmd(&self) -> impl IntoIterator<Item = impl Into<std::borrow::Cow<'_, str>>> {
        [
            "sh",
            "-c",
            "echo waiting > /tmp/startup-state; \
             while [ \"$(cat /tmp/startup-state)\" != go ]; do sleep 0.01; done; \
             echo blocked > /tmp/startup-state; \
             while test -f /tmp/log-gate; do sleep 0.01; done; \
             sleep 0.3; touch /tmp/ready-marker; echo ready > /tmp/startup-state; \
             echo READY; exec sleep 300",
        ]
    }

    fn exec_before_ready(&self, _state: ContainerState) -> ContainerResult<Vec<ExecCommand>> {
        self.0.before_ready.fetch_add(1, Ordering::SeqCst);
        self.0.before_ready_entered.notify_one();
        let gate = if self.0.gate_ready.load(Ordering::SeqCst) {
            "touch /tmp/log-gate"
        } else {
            "rm -f /tmp/log-gate"
        };
        Ok(vec![ExecCommand::new([
            "sh".to_owned(),
            "-c".to_owned(),
            format!(
                "while [ \"$(cat /tmp/startup-state 2>/dev/null)\" != waiting ]; do sleep 0.01; done; \
                 rm -f /tmp/ready-marker; {gate}; echo go > /tmp/startup-state"
            ),
        ])
        .with_cmd_ready_condition(CmdWaitFor::exit_code(0))])
    }

    fn exec_after_start(&self, _state: ContainerState) -> ContainerResult<Vec<ExecCommand>> {
        self.0.after_start.fetch_add(1, Ordering::SeqCst);
        if self.0.fail_after_start.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("initialization failed").into());
        }
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn failed_restart_is_not_adopted_as_successfully_initialized() -> anyhow::Result<()> {
    let scope = scope();
    let hooks = Arc::new(RestartHooks::default());
    let request = || {
        RestartImage(hooks.clone())
            .with_label(SCOPE_LABEL, &scope)
            .with_reuse(ReuseDirective::Always)
            .with_startup_timeout(Duration::from_secs(20))
    };
    let owner = request().start().await?;
    owner.stop().await?;
    hooks.fail_after_start.store(true, Ordering::SeqCst);
    let failed = request().start().await;
    hooks.fail_after_start.store(false, Ordering::SeqCst);
    let next = request().start().await;
    let rejected = matches!(
        next,
        Err(TestcontainersError::Reuse(
            testcontainers::core::ReuseError::IncompleteStartup { .. }
        ))
    );
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let running = docker
        .inspect_container(owner.id(), None)
        .await?
        .state
        .and_then(|state| state.running);
    owner.rm().await?;
    assert!(matches!(failed, Err(TestcontainersError::Io(_))));
    assert!(
        rejected,
        "unfinished hooks must not be skipped on the next acquisition"
    );
    assert_eq!(
        running,
        Some(true),
        "failure must preserve the existing container"
    );
    assert_eq!(hooks.after_start.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn restarted_container_waits_for_new_logs_and_runs_hooks_once_per_start() -> anyhow::Result<()>
{
    let scope = scope();
    let hooks = Arc::new(RestartHooks::default());
    let request = || {
        RestartImage(hooks.clone())
            .with_label(SCOPE_LABEL, &scope)
            .with_reuse(ReuseDirective::Always)
            .with_startup_timeout(Duration::from_secs(20))
    };
    let first = request().start().await?;
    hooks.before_ready_entered.notified().await;
    first.stop().await?;
    hooks.gate_ready.store(true, Ordering::SeqCst);
    let mut restarting = tokio::spawn(request().start());
    tokio::time::timeout(
        Duration::from_secs(20),
        hooks.before_ready_entered.notified(),
    )
    .await?;
    first.exec(
        ExecCommand::new(["sh", "-c", "while [ \"$(cat /tmp/startup-state 2>/dev/null)\" != blocked ]; do sleep 0.01; done"])
            .with_cmd_ready_condition(CmdWaitFor::exit_code(0))
    ).await?;
    let early = tokio::time::timeout(Duration::from_millis(100), &mut restarting)
        .await
        .ok();
    let waited = early.is_none();
    first
        .exec(
            ExecCommand::new(["rm", "-f", "/tmp/log-gate"])
                .with_cmd_ready_condition(CmdWaitFor::exit_code(0)),
        )
        .await?;
    let restarted = match early {
        Some(result) => result??,
        None => restarting.await??,
    };
    let marker_present = restarted
        .exec(
            ExecCommand::new(["test", "-f", "/tmp/ready-marker"])
                .with_cmd_ready_condition(CmdWaitFor::exit_code(0)),
        )
        .await
        .is_ok();
    let reused_running = request().start().await?;
    let same_id = first.id() == restarted.id() && first.id() == reused_running.id();
    remove_all(vec![first, restarted, reused_running]).await?;
    assert!(same_id);
    assert!(
        waited,
        "restart must wait for the gated READY of the new run"
    );
    assert!(
        marker_present,
        "previous-run READY must not satisfy a restart"
    );
    assert_eq!(hooks.before_ready.load(Ordering::SeqCst), 2);
    assert_eq!(hooks.after_start.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn cancelled_creator_is_removed_before_next_acquisition() -> anyhow::Result<()> {
    let scope = scope();
    let initial_hook = Arc::new(StartupHook::default());
    let creator = tokio::spawn(
        HookImage(initial_hook.clone())
            .with_label(SCOPE_LABEL, &scope)
            .with_container_name(&scope)
            .with_reuse(ReuseDirective::Always)
            .start(),
    );
    tokio::time::timeout(Duration::from_secs(20), initial_hook.entered.notified()).await?;
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let old_id = docker
        .inspect_container(&scope, None)
        .await?
        .id
        .expect("created container has an ID");
    creator.abort();
    let cancelled = creator.await.unwrap_err().is_cancelled();
    let old_inspect = docker.inspect_container(&old_id, None).await;
    let next_hook = Arc::new(StartupHook::default());
    next_hook.release.notify_one();
    let next = tokio::time::timeout(
        Duration::from_secs(20),
        HookImage(next_hook.clone())
            .with_label(SCOPE_LABEL, &scope)
            .with_container_name(&scope)
            .with_reuse(ReuseDirective::Always)
            .start(),
    )
    .await??;
    let new_id = next.id().to_owned();
    next.rm().await?;
    assert!(cancelled);
    assert!(matches!(
        old_inspect,
        Err(
            testcontainers::bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            }
        )
    ));
    assert_ne!(old_id, new_id);
    assert_eq!(next_hook.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn legacy_named_container_without_identity_is_not_adopted() -> anyhow::Result<()> {
    let scope = scope();
    let existing = image(&scope)
        .with_container_name(&scope)
        .with_reuse(ReuseDirective::Never)
        .start()
        .await?;
    let result = image(&scope).with_container_name(&scope).start().await;
    let rejected = match result {
        Ok(container) => {
            drop(container);
            false
        }
        Err(TestcontainersError::Reuse(ReuseError::Conflict { name })) => name == scope,
        Err(_) => false,
    };
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let running = docker
        .inspect_container(existing.id(), None)
        .await?
        .state
        .and_then(|state| state.running);
    existing.rm().await?;
    assert!(rejected);
    assert_eq!(running, Some(true));
    Ok(())
}

#[tokio::test]
async fn explicit_name_does_not_adopt_a_different_reuse_scope() -> anyhow::Result<()> {
    for (owner_policy, requested_policy) in [
        (ReuseDirective::Always, ReuseDirective::CurrentSession),
        (ReuseDirective::CurrentSession, ReuseDirective::Always),
    ] {
        let scope = scope();
        let owner = image(&scope)
            .with_container_name(&scope)
            .with_reuse(owner_policy)
            .start()
            .await?;
        let result = image(&scope)
            .with_container_name(&scope)
            .with_reuse(requested_policy)
            .start()
            .await;
        let rejected = match result {
            Ok(container) => {
                drop(container);
                false
            }
            Err(TestcontainersError::Reuse(ReuseError::Conflict { name })) => name == scope,
            Err(_) => false,
        };
        let docker = testcontainers::core::client::docker_client_instance().await?;
        let running = docker
            .inspect_container(owner.id(), None)
            .await?
            .state
            .and_then(|state| state.running);
        owner.rm().await?;
        assert!(
            rejected,
            "reuse scopes must not silently replace each other"
        );
        assert_eq!(running, Some(true));
    }
    Ok(())
}

#[tokio::test]
async fn immediate_ready_survives_restart_and_running_acquisition() -> anyhow::Result<()> {
    let scope = scope();
    let first = image(&scope).start().await?;
    first.stop().await?;
    let restarted = image(&scope)
        .with_startup_timeout(Duration::from_secs(20))
        .start()
        .await?;
    let borrower = image(&scope)
        .with_startup_timeout(Duration::from_secs(20))
        .start()
        .await?;
    let same = first.id() == restarted.id() && first.id() == borrower.id();
    remove_all(vec![first, restarted, borrower]).await?;
    assert!(same);
    Ok(())
}

#[tokio::test]
async fn persistent_scope_overrides_an_inherited_session_label() -> anyhow::Result<()> {
    let scope = scope();
    let built = GenericBuildableImage::new(&scope, "test")
        .with_dockerfile_string(
            "FROM alpine:3.22\nLABEL org.testcontainers.session-id=image-default\n",
        )
        .build_image()
        .await?;
    let request = || {
        built
            .clone()
            .with_wait_for(WaitFor::message_on_stdout("READY"))
            .with_cmd(COMMAND)
            .with_reuse(ReuseDirective::Always)
    };
    let first = request().start().await?;
    let second = request().start().await?;
    let same = first.id() == second.id();
    remove_all(vec![first, second]).await?;
    testcontainers::core::client::docker_client_instance()
        .await?
        .remove_image(
            &format!("{scope}:test"),
            None::<testcontainers::bollard::query_parameters::RemoveImageOptions>,
            None,
        )
        .await?;
    assert!(same);
    Ok(())
}

#[tokio::test]
async fn lock_wait_and_readiness_share_one_timeout_budget() -> anyhow::Result<()> {
    // Exercise both acquiring the original and creating after its cancelled startup.
    for cancel_creator in [false, true] {
        let scope = scope();
        let hook = Arc::new(StartupHook::default());
        let creator = tokio::spawn(
            HookImage(hook.clone())
                .with_label(SCOPE_LABEL, &scope)
                .with_reuse(ReuseDirective::Always)
                .start(),
        );
        tokio::time::timeout(Duration::from_secs(20), hook.entered.notified()).await?;
        let mut follower = tokio::spawn(
            GenericImage::new("alpine", "3.22")
                .with_wait_for(WaitFor::message_on_stdout("NEVER PRINTED"))
                .with_cmd(COMMAND)
                .with_label(SCOPE_LABEL, &scope)
                .with_reuse(ReuseDirective::Always)
                .with_startup_timeout(Duration::from_secs(3))
                .start(),
        );
        // Poll the follower while its lock is held, consuming most of its budget.
        let early = tokio::time::timeout(Duration::from_secs(2), &mut follower).await;
        let owner = if cancel_creator {
            creator.abort();
            assert!(creator.await.unwrap_err().is_cancelled());
            None
        } else {
            hook.release.notify_one();
            Some(creator.await??)
        };
        let result = match early {
            Ok(result) => Some(result),
            Err(_) => match tokio::time::timeout(Duration::from_secs(2), &mut follower).await {
                Ok(result) => Some(result),
                Err(_) => {
                    follower.abort();
                    let _ = follower.await;
                    None
                }
            },
        };
        if let Some(owner) = owner {
            owner.rm().await?;
        }
        assert!(
            matches!(
                result,
                Some(Ok(Err(TestcontainersError::WaitContainer(
                    WaitContainerError::StartupTimeout
                ))))
            ),
            "the lock wait must reduce the remaining startup budget (cancel={cancel_creator})"
        );
    }
    Ok(())
}

#[tokio::test]
async fn maximum_startup_timeout_supports_creation_acquisition_and_restart() -> anyhow::Result<()> {
    let scope = scope();
    let request = || image(&scope).with_startup_timeout(Duration::MAX);
    let first = request().start().await?;
    let borrower = request().start().await?;
    first.stop().await?;
    let restarted = request().start().await?;
    let same = first.id() == borrower.id() && first.id() == restarted.id();
    remove_all(vec![first, borrower, restarted]).await?;
    assert!(same);
    Ok(())
}

#[tokio::test]
async fn fast_exit_does_not_move_the_restart_readiness_boundary() -> anyhow::Result<()> {
    use futures::TryStreamExt;
    use testcontainers::bollard::query_parameters::WaitContainerOptions;

    let scope = scope();
    let request = || {
        GenericImage::new("alpine", "3.22")
            .with_wait_for(WaitFor::message_on_stdout("READY"))
            .with_cmd(["sh", "-c", "echo READY"])
            .with_label(SCOPE_LABEL, &scope)
            .with_reuse(ReuseDirective::Always)
            .with_startup_timeout(Duration::from_secs(20))
    };
    let first = request().start().await?;
    let docker = testcontainers::core::client::docker_client_instance().await?;
    docker
        .wait_container(first.id(), None::<WaitContainerOptions>)
        .try_next()
        .await?;
    let restarted = request().start().await?;
    docker
        .wait_container(restarted.id(), None::<WaitContainerOptions>)
        .try_next()
        .await?;
    // Another restart must remain possible: successful readiness clears the
    // initialization marker even when the command has already exited.
    let next = request().start().await?;
    let same = first.id() == restarted.id() && first.id() == next.id();
    remove_all(vec![first, restarted, next]).await?;
    assert!(same);
    Ok(())
}
