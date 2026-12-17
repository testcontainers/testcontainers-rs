use std::{fmt, ops::Deref, sync::Arc, time::Duration};

use self::log_consumer::LogConsumerTask;
#[cfg(feature = "host-port-exposure")]
use super::host::HostPortExposure;
use crate::{
    core::{
        async_drop,
        cleanup::ContainerResource,
        copy::CopyFileFromContainer,
        error::{Result, TestcontainersError},
        ContainerState,
    },
    ContainerRequest, Image,
};

pub(super) mod exec;
mod log_consumer;
pub(crate) mod raw;

/// Represents a running docker container that has been started using an async client.
///
/// Containers have a [`custom destructor`][drop_impl] that removes them as soon as they
/// go out of scope. However, async drop is not available in rust yet. This implementation
/// is using block_on.
///
/// On multi-thread Tokio runtimes, removal also waits up to five seconds for log
/// consumers. On current-thread runtimes, Drop cancels pending log delivery;
/// call [`rm`](Self::rm) explicitly to wait for it before removal.
///
/// ```rust,no_run
/// use testcontainers::*;
/// #[tokio::test]
/// async fn a_test() {
///     let container = MyImage::default().start().await.unwrap();
///     // Docker container is stopped/removed at the end of this scope.
/// }
/// ```
///
/// [drop_impl]: struct.ContainerAsync.html#impl-Drop
pub struct ContainerAsync<I: Image> {
    pub(super) raw: raw::RawContainer,
    image: ContainerRequest<I>,
    resource: Arc<ContainerResource>,
    dropped: bool,
    log_task: Option<LogConsumerTask>,
    #[cfg(feature = "host-port-exposure")]
    host_port_exposure: Option<HostPortExposure>,
}

impl<I> ContainerAsync<I>
where
    I: Image,
{
    /// Constructs a new container given an id, a docker client and the image.
    /// ContainerAsync::new().await
    pub(crate) async fn new(
        resource: Arc<ContainerResource>,
        container_req: ContainerRequest<I>,
        #[cfg(feature = "host-port-exposure")] host_port_exposure: Option<HostPortExposure>,
    ) -> Result<ContainerAsync<I>> {
        let ready_conditions = container_req.ready_conditions();
        let container = Self::construct(
            resource,
            container_req,
            #[cfg(feature = "host-port-exposure")]
            host_port_exposure,
        );
        let state = ContainerState::from_container(&container).await?;
        for cmd in container.image().exec_before_ready(state)? {
            container.exec(cmd).await?;
        }
        container.block_until_ready(ready_conditions).await?;
        Ok(container)
    }

    pub(crate) fn construct(
        resource: Arc<ContainerResource>,
        mut container_req: ContainerRequest<I>,
        #[cfg(feature = "host-port-exposure")] host_port_exposure: Option<HostPortExposure>,
    ) -> ContainerAsync<I> {
        let log_consumers = std::mem::take(&mut container_req.log_consumers);
        let mut container = ContainerAsync {
            raw: raw::RawContainer::new(resource.id().to_owned(), resource.client().clone()),
            image: container_req,
            resource,
            dropped: false,
            log_task: None,
            #[cfg(feature = "host-port-exposure")]
            host_port_exposure,
        };

        if !log_consumers.is_empty() {
            container.log_task = Some(LogConsumerTask::start(
                container.docker_client().clone(),
                container.id().to_owned(),
                log_consumers,
            ));
        }

        container
    }

    /// Commit lifecycle policy only after startup and hooks have succeeded.
    pub(crate) fn finish_startup(&self) -> Result<()> {
        #[cfg(feature = "watchdog")]
        crate::watchdog::commit(&self.resource)?;
        Ok(())
    }

    /// Returns a reference to the [`Image`] of this container.
    ///
    /// [`Image`]: trait.Image.html
    pub fn image(&self) -> &I {
        self.image.image()
    }

    /// Starts the container.
    pub async fn start(&self) -> Result<()> {
        self.raw.start().await?;
        let state = ContainerState::from_container(self).await?;
        for cmd in self.image().exec_after_start_async(state).await? {
            self.raw.exec(cmd).await?;
        }
        Ok(())
    }

    /// Stops the container with timeout before issuing SIGKILL (not the same with `pause`).
    ///
    /// Set Some(-1) to wait indefinitely, None to use system configured default and Some(0)
    /// to forcibly stop the container immediately - otherwise the runtime will issue SIGINT
    /// and then wait timeout_seconds seconds for the process to stop before issuing SIGKILL.
    pub async fn stop_with_timeout(&self, timeout_seconds: Option<i32>) -> Result<()> {
        log::debug!(
            "Stopping docker container {} with {} second timeout",
            self.id(),
            timeout_seconds
                .map(|t| t.to_string())
                .unwrap_or("'system default'".into())
        );

        self.docker_client()
            .stop(self.id(), timeout_seconds)
            .await?;
        Ok(())
    }

    /// Pause the container.
    /// [Docker Engine API](https://docs.docker.com/reference/api/engine/version/v1.48/#tag/Container/operation/ContainerPause)
    pub async fn pause(&self) -> Result<()> {
        self.docker_client().pause(self.id()).await?;
        Ok(())
    }

    /// Resume/Unpause the container.
    /// [Docker Engine API](https://docs.docker.com/reference/api/engine/version/v1.48/#tag/Container/operation/ContainerUnpause)
    pub async fn unpause(&self) -> Result<()> {
        self.docker_client().unpause(self.id()).await?;
        Ok(())
    }

    /// Returns whether the container is still running.
    pub async fn is_running(&self) -> Result<bool> {
        let status = self.docker_client().container_is_running(self.id()).await?;
        Ok(status)
    }

    /// Returns `Some(exit_code)` when the container is finished and `None` when the container is still running.
    pub async fn exit_code(&self) -> Result<Option<i64>> {
        let exit_code = self.docker_client().container_exit_code(self.id()).await?;
        Ok(exit_code)
    }

    /// Copies a single file from the container into an arbitrary target implementing [`CopyFileFromContainer`].
    ///
    /// # Behavior
    /// - Regular files are streamed directly into the target (e.g. `PathBuf`, `Vec<u8>`).
    /// - Additional archive entries (metadata or other files) are skipped after the first regular file.
    /// - If `container_path` resolves to a directory, an error is returned and no data is written.
    /// - Symlink handling follows Docker's `GET /containers/{id}/archive` endpoint behavior without extra processing.
    pub async fn copy_file_from<T>(
        &self,
        container_path: impl Into<String>,
        target: T,
    ) -> Result<T::Output>
    where
        T: CopyFileFromContainer,
    {
        let container_path = container_path.into();
        self.raw.copy_file_from(container_path, target).await
    }

    fn cleanup(&mut self) -> ContainerCleanup {
        ContainerCleanup {
            resource: self.resource.clone(),
            logs: self.log_task.take(),
        }
    }

    /// Removes the container.
    ///
    /// When log consumers are configured, force-stops the container and waits up to five
    /// seconds for pending log delivery before removing it. A slow or failed
    /// consumer does not prevent removal. Once polled, cleanup continues on the
    /// current runtime even if the caller cancels this future. The runtime must
    /// remain running for cleanup to finish.
    pub async fn rm(mut self) -> Result<()> {
        log::debug!("Deleting docker container {}", self.id());

        let cleanup = self.cleanup();
        self.dropped = true;
        #[cfg(feature = "watchdog")]
        let removal_request = crate::watchdog::request_removal(&cleanup.resource);
        // The task owns cleanup without requiring the image to be 'static.
        // Cancelling its waiter does not discard an in-progress operation.
        tokio::spawn(async move {
            #[cfg(feature = "watchdog")]
            let _removal_request = removal_request;
            let resource = cleanup.resource.clone();
            let result = cleanup.remove().await;
            // Previously a failed explicit rm dropped the consumed handle and
            // retried ordinary cleanup. Preserve that behavior without moving I
            // into a 'static task.
            if result.is_err() && resource.policy().remove_on_drop() {
                if let Err(error) = (ContainerCleanup {
                    resource,
                    logs: None,
                })
                .remove()
                .await
                {
                    log::error!("Failed to retry explicit container removal: {error}");
                }
            }
            result
        })
        .await
        .map_err(TestcontainersError::other)?
    }
}

pub(crate) struct ContainerCleanup {
    resource: Arc<ContainerResource>,
    logs: Option<LogConsumerTask>,
}

impl ContainerCleanup {
    const STOP_TIMEOUT: Duration = Duration::from_secs(5);

    pub(crate) fn for_resource(resource: Arc<ContainerResource>) -> Self {
        Self {
            resource,
            logs: None,
        }
    }

    async fn drain_logs(&mut self) {
        if let Some(logs) = self.logs.take() {
            // Keep the existing forced-removal semantics; first close the log stream
            // while the container and its buffered Docker logs still exist.
            match tokio::time::timeout(
                Self::STOP_TIMEOUT,
                self.resource.client().stop(self.resource.id(), Some(0)),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => log::debug!(
                    "Failed to stop container {} before draining logs: {error}",
                    self.resource.id()
                ),
                Err(_) => log::warn!(
                    "Timed out stopping container {} before draining logs",
                    self.resource.id()
                ),
            }
            logs.drain(self.resource.id()).await;
        }
    }

    async fn remove(mut self) -> Result<()> {
        #[cfg(feature = "reusable-containers")]
        crate::core::reuse::ReusableResources::reconcile_siblings(&self.resource).await;
        let resource = self.resource.clone();
        let removal = resource.removal().await;
        self.drain_logs().await;
        let result = removal.remove().await;
        self.update_tracking();
        result.map_err(Into::into)
    }

    /// A synchronous Drop bridge cannot wait for a gate held by its caller.
    pub(crate) async fn remove_on_drop(mut self, runtime: tokio::runtime::Handle) -> Result<()> {
        self.drain_logs().await;
        let result = self.resource.try_remove().await;
        self.update_tracking();
        if !self.resource.container_present() && !self.resource.ownership_released() {
            runtime.spawn(async move {
                if let Err(error) = self.remove().await {
                    log::error!("Failed to finish deferred container cleanup: {error}");
                }
            });
        }
        result.map(|_| ()).map_err(Into::into)
    }

    fn update_tracking(&self) {
        #[cfg(feature = "reusable-containers")]
        if !self.resource.container_present() {
            crate::core::reuse::ReusableResources::forget(&self.resource);
        }
        #[cfg(feature = "watchdog")]
        if self.resource.ownership_released() {
            crate::watchdog::unregister(self.resource.key());
        }
    }
}

impl<I> fmt::Debug for ContainerAsync<I>
where
    I: fmt::Debug + Image,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut repr = f.debug_struct("ContainerAsync");

        repr.field("id", &self.id())
            .field("image", &self.image)
            .field("command", &self.docker_client().config.command())
            .field("resource", &self.resource)
            .field("dropped", &self.dropped);

        #[cfg(feature = "host-port-exposure")]
        repr.field(
            "host_port_exposure",
            &self.host_port_exposure.as_ref().map(|_| true),
        );

        repr.finish()
    }
}

impl<I> Drop for ContainerAsync<I>
where
    I: Image,
{
    fn drop(&mut self) {
        #[cfg(feature = "host-port-exposure")]
        if let Some(mut exposure) = self.host_port_exposure.take() {
            exposure.shutdown();
        }

        if !self.dropped && self.resource.policy().remove_on_drop() {
            let id = self.id().to_string();
            let mut cleanup = self.cleanup();
            if cleanup.logs.is_some()
                && tokio::runtime::Handle::current().runtime_flavor()
                    == tokio::runtime::RuntimeFlavor::CurrentThread
            {
                // Drop blocks the caller's only executor thread. Cancel its log
                // task rather than waiting for work that cannot make progress.
                // Explicit rm().await can drain logs on either runtime flavor.
                cleanup.logs = None;
            }

            let runtime = tokio::runtime::Handle::current();
            let drop_task = async move {
                log::trace!("Drop was called for container {id}, cleaning up");
                if let Err(e) = cleanup.remove_on_drop(runtime).await {
                    log::error!("Failed to remove container on drop: {e}");
                    return;
                }
                log::debug!("Container {id} was successfully dropped");
            };

            async_drop::async_drop(drop_task);
        }
    }
}

impl<I: Image> Deref for ContainerAsync<I> {
    type Target = raw::RawContainer;

    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncBufReadExt;

    #[cfg(feature = "http_wait_plain")]
    use crate::core::{wait::HttpWaitStrategy, ContainerPort, ContainerState, ExecCommand};
    use crate::{
        core::WaitFor, images::generic::GenericImage, runners::AsyncRunner, Image, ImageExt,
    };

    #[tokio::test]
    async fn async_custom_healthcheck_is_applied() -> anyhow::Result<()> {
        use std::time::Duration;

        use crate::core::Healthcheck;

        let healthcheck = Healthcheck::cmd_shell("test -f /etc/passwd")
            .with_interval(Duration::from_secs(1))
            .with_timeout(Duration::from_secs(1))
            .with_retries(2);

        let container = GenericImage::new("alpine", "latest")
            .with_cmd(["sleep", "30"])
            .with_health_check(healthcheck)
            .with_ready_conditions(vec![WaitFor::healthcheck()])
            .start()
            .await?;

        let inspect_info = container.docker_client().inspect(container.id()).await?;
        assert!(inspect_info.config.is_some());

        let config = inspect_info
            .config
            .expect("Container config must be present");
        assert!(config.healthcheck.is_some());

        let healthcheck_config = config
            .healthcheck
            .expect("Healthcheck config must be present");
        assert_eq!(
            healthcheck_config.test,
            Some(vec![
                "CMD-SHELL".to_string(),
                "test -f /etc/passwd".to_string()
            ])
        );
        assert_eq!(healthcheck_config.interval, Some(1_000_000_000));
        assert_eq!(healthcheck_config.timeout, Some(1_000_000_000));
        assert_eq!(healthcheck_config.retries, Some(2));
        assert_eq!(healthcheck_config.start_period, None);

        assert!(container.is_running().await?);
        Ok(())
    }

    #[tokio::test]
    async fn async_pause_and_unpause() -> anyhow::Result<()> {
        let container = GenericImage::new("alpine", "latest")
            .with_cmd(["sleep", "30"])
            .start()
            .await?;

        container.pause().await?;
        assert_eq!(paused(&container).await?, Some(true));

        container.unpause().await?;
        assert_eq!(paused(&container).await?, Some(false));
        Ok(())
    }

    async fn paused<I: Image>(
        container: &super::ContainerAsync<I>,
    ) -> anyhow::Result<Option<bool>> {
        let inspect_info = container.docker_client().inspect(container.id()).await?;
        Ok(inspect_info.state.and_then(|state| state.paused))
    }

    #[tokio::test]
    async fn async_logs_are_accessible() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image.start().await?;

        let stderr = container.stderr(true);

        // it's possible to send logs into background task
        let log_follower_task = tokio::spawn(async move {
            let mut stderr_lines = stderr.lines();
            let expected_messages = [
                "DELAY_START_MSEC: 0",
                "Sleeping for 0 ms",
                "Starting server on port 8080",
                "Sleeping for 0 ms",
                "Starting server on port 8081",
                "Ready, listening on 8080 and 8081",
            ];
            for expected_message in expected_messages {
                let line = stderr_lines.next_line().await?.expect("line must exist");
                if !line.contains(expected_message) {
                    anyhow::bail!(
                        "Log message ('{}') doesn't contain expected message ('{}')",
                        line,
                        expected_message
                    );
                }
            }
            Ok(())
        });
        log_follower_task
            .await
            .map_err(|_| anyhow::anyhow!("failed to join log follower task"))??;

        // logs are accessible after container is stopped
        container.stop().await?;

        // stdout is empty
        let stdout = String::from_utf8(container.stdout_to_vec().await?)?;
        assert_eq!(stdout, "");
        // stderr contains 6 lines
        let stderr = String::from_utf8(container.stderr_to_vec().await?)?;
        assert_eq!(
            stderr.lines().count(),
            6,
            "unexpected stderr size: {stderr}",
        );

        // start again to test eof on drop
        container.start().await?;

        // create logger task which reads logs from container up to EOF
        let container_id = container.id().to_string();
        let stderr = container.stderr(true);
        let logger_task = tokio::spawn(async move {
            let mut stderr_lines = stderr.lines();
            while let Some(result) = stderr_lines.next_line().await.transpose() {
                match result {
                    Ok(line) => {
                        log::debug!(target: "container", "[{container_id}]:{}", line);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                        log::debug!(target: "container", "[{container_id}] EOF");
                        break;
                    }
                    Err(err) => Err(err)?,
                }
            }
            Ok::<_, anyhow::Error>(())
        });

        drop(container);
        let res = logger_task
            .await
            .map_err(|_| anyhow::anyhow!("failed to join log follower task"))?;
        assert!(
            res.is_ok(),
            "UnexpectedEof is handled after dropping the container"
        );

        Ok(())
    }

    #[cfg(feature = "reusable-containers")]
    #[tokio::test]
    async fn async_containers_are_reused() -> anyhow::Result<()> {
        use crate::{core::reuse::session_id, ImageExt};

        let labels = [
            ("foo", "bar"),
            ("baz", "qux"),
            ("test-name", "async_containers_are_reused"),
        ];

        let initial_image = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_reuse(crate::ReuseDirective::CurrentSession)
            .with_labels(labels);

        let reused_image = initial_image
            .image
            .clone()
            .with_reuse(crate::ReuseDirective::CurrentSession)
            .with_labels(labels);

        let initial_container = initial_image.start().await?;
        let reused_container = reused_image.start().await?;

        assert_eq!(initial_container.id(), reused_container.id());

        let client = crate::core::client::docker_client_instance().await?;

        let filters = std::collections::HashMap::from_iter([(
            "label".to_string(),
            labels
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .chain([
                    "org.testcontainers.managed-by=testcontainers".to_string(),
                    format!("org.testcontainers.session-id={}", session_id()),
                ])
                .collect(),
        )]);

        let options = bollard::query_parameters::ListContainersOptionsBuilder::new()
            .all(false)
            .limit(2)
            .size(false)
            .filters(&filters)
            .build();

        let containers = client.list_containers(Some(options)).await?;

        assert_eq!(containers.len(), 1);

        assert_eq!(
            Some(initial_container.id()),
            containers.first().unwrap().id.as_deref()
        );

        reused_container.rm().await.map_err(anyhow::Error::from)
    }

    #[cfg(feature = "reusable-containers")]
    #[tokio::test]
    async fn async_reused_containers_are_not_confused() -> anyhow::Result<()> {
        use std::collections::HashSet;

        use crate::{ImageExt, ReuseDirective};

        let labels = [
            ("foo", "bar"),
            ("baz", "qux"),
            ("test-name", "async_reused_containers_are_not_confused"),
        ];

        let initial_image = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_reuse(ReuseDirective::Always)
            .with_labels(labels);

        let similar_image = initial_image
            .image
            .clone()
            .with_reuse(ReuseDirective::Never)
            .with_labels(&initial_image.labels);

        let initial_container = initial_image.start().await?;
        let similar_container = similar_image.start().await?;

        assert_ne!(initial_container.id(), similar_container.id());

        let client = crate::core::client::docker_client_instance().await?;

        let filters = std::collections::HashMap::from_iter([(
            "label".to_string(),
            labels
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .chain(["org.testcontainers.managed-by=testcontainers".to_string()])
                .collect(),
        )]);

        let options = bollard::query_parameters::ListContainersOptionsBuilder::new()
            .all(false)
            .limit(2)
            .size(false)
            .filters(&filters)
            .build();

        let containers = client.list_containers(Some(options)).await?;

        assert_eq!(containers.len(), 2);

        let container_ids = containers
            .iter()
            .filter_map(|container| container.id.as_deref())
            .collect::<std::collections::HashSet<_>>();

        assert_eq!(
            container_ids,
            HashSet::from_iter([initial_container.id(), similar_container.id()])
        );

        initial_container.rm().await?;
        similar_container.rm().await.map_err(anyhow::Error::from)
    }

    #[cfg(feature = "reusable-containers")]
    #[tokio::test]
    async fn async_reusable_containers_are_not_dropped() -> anyhow::Result<()> {
        use bollard::query_parameters::InspectContainerOptions;

        use crate::{ImageExt, ReuseDirective};

        let client = crate::core::client::docker_client_instance().await?;

        let image = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_reuse(ReuseDirective::Always)
            .with_labels([
                ("foo", "bar"),
                ("baz", "qux"),
                ("test-name", "async_reusable_containers_are_not_dropped"),
            ]);

        let container_id = {
            let container = image.start().await?;

            assert!(!container.dropped);

            container.id().to_string()
        };

        assert!(client
            .inspect_container(&container_id, None::<InspectContainerOptions>)
            .await?
            .state
            .and_then(|state| state.running)
            .unwrap_or(false));

        client
            .remove_container(
                &container_id,
                Some(
                    bollard::query_parameters::RemoveContainerOptionsBuilder::new()
                        .force(true)
                        .build(),
                ),
            )
            .await
            .map_err(anyhow::Error::from)
    }

    #[cfg(feature = "http_wait_plain")]
    #[tokio::test]
    async fn exec_before_ready_is_ran() {
        use crate::core::CmdWaitFor;

        struct ExecBeforeReady {}

        impl Image for ExecBeforeReady {
            fn name(&self) -> &str {
                "testcontainers/helloworld"
            }

            fn image_selection(&self) -> crate::core::ImageSelection {
                crate::core::ImageSelection::from_tag("1.2.0")
            }

            fn ready_conditions(&self) -> Vec<WaitFor> {
                vec![WaitFor::http(
                    HttpWaitStrategy::new("/ping")
                        .with_port(ContainerPort::Tcp(8080))
                        .with_expected_status_code(200u16),
                )]
            }

            fn expose_ports(&self) -> &[ContainerPort] {
                &[ContainerPort::Tcp(8080)]
            }

            #[allow(unused)]
            fn exec_before_ready(
                &self,
                cs: ContainerState,
            ) -> crate::core::error::Result<Vec<ExecCommand>> {
                Ok(vec![ExecCommand::new(vec![
                    "/bin/sh",
                    "-c",
                    "echo 'exec_before_ready ran!' > /opt/hello",
                ])
                .with_cmd_ready_condition(CmdWaitFor::exit())])
            }
        }

        let container = ExecBeforeReady {};
        let container = container.start().await.unwrap();
        let mut exec_result = container
            .exec(
                ExecCommand::new(vec!["cat", "/opt/hello"])
                    .with_cmd_ready_condition(CmdWaitFor::exit()),
            )
            .await
            .unwrap();
        let stdout = exec_result.stdout_to_vec().await.unwrap();
        let output = String::from_utf8(stdout).unwrap();
        assert_eq!(output, "exec_before_ready ran!\n");
    }

    #[tokio::test]
    async fn async_containers_custom_ready_conditions_are_used() {
        #[derive(Debug, Default)]
        pub struct HelloWorld;

        impl Image for HelloWorld {
            fn name(&self) -> &str {
                "testcontainers/helloworld"
            }

            fn image_selection(&self) -> crate::core::ImageSelection {
                crate::core::ImageSelection::from_tag("1.3.0")
            }

            fn ready_conditions(&self) -> Vec<WaitFor> {
                vec![WaitFor::message_on_stderr("This won't happen")]
            }
        }

        let container = HelloWorld {}
            .with_ready_conditions(vec![WaitFor::message_on_stderr("Ready, listening on")]);
        let _ = container.start().await.unwrap();
    }
}
