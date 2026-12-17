use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use bollard::{
    errors::Error as BollardError,
    models::{
        ContainerCreateBody, HostConfig, HostConfigCgroupnsModeEnum, PortBinding, ResourcesUlimits,
    },
    query_parameters::{CreateContainerOptions, CreateContainerOptionsBuilder},
};

#[cfg(feature = "reusable-containers")]
use self::reuse::ReuseRequest;
use self::startup::StartupDeadline;
#[cfg(feature = "host-port-exposure")]
use crate::core::containers::host::HostPortExposure;
#[cfg(feature = "reusable-containers")]
use crate::core::reuse::ReuseCoordinator;
#[cfg(all(feature = "reusable-containers", feature = "host-port-exposure"))]
use crate::{core::ReuseError, ReuseDirective};
use crate::{
    core::{
        async_drop,
        cleanup::{CleanupPolicy, ContainerResource},
        client::{Client, ClientError},
        containers::async_container::ContainerCleanup,
        error::Result,
        mounts::{AccessMode, Mount, MountType},
        network::{NetworkLease, PreparedNetwork, PreparedNetworkUse},
        CgroupnsMode, ContainerState,
    },
    ContainerAsync, ContainerRequest, Image,
};

#[cfg(feature = "reusable-containers")]
mod reuse;
mod startup;

const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Owns prepared leases until their attachments may be used by the container.
/// Cleanup belongs to startup orchestration; leases and metadata have passive drops.
#[derive(Default)]
struct NetworkPreparation {
    networks: Vec<PreparedNetwork>,
}

impl NetworkPreparation {
    fn take_primary(&mut self) -> Vec<Arc<NetworkLease>> {
        let primary: Vec<_> = self
            .networks
            .extract_if(.., |prepared| {
                matches!(prepared.usage, PreparedNetworkUse::Primary)
            })
            .map(|prepared| Arc::new(prepared.lease))
            .collect();
        // An ID-selected primary can also occur as a later named attachment.
        // Discard duplicate ownership while the primary lease is retained;
        // rollback must not release it after failed removal drops the resource.
        self.networks.retain(|prepared| {
            !primary
                .iter()
                .any(|lease| lease.same_network(&prepared.lease))
        });
        primary
    }

    fn transfer(&mut self, name: &str, resource: &ContainerResource) -> Result<()> {
        if let Some(index) = self.networks.iter().position(|prepared| {
            matches!(&prepared.usage, PreparedNetworkUse::Additional(selected) if selected == name)
        }) {
            let prepared = self.networks.swap_remove(index);
            if let Err(lease) = resource.retain_network(prepared.lease) {
                self.networks.push(PreparedNetwork { usage: prepared.usage, lease });
                return Err(crate::TestcontainersError::other(StartupRemoved));
            }
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("container was removed during startup")]
struct StartupRemoved;

impl Drop for NetworkPreparation {
    fn drop(&mut self) {
        let networks = std::mem::take(&mut self.networks);
        if networks.is_empty() {
            return;
        }
        let runtime = tokio::runtime::Handle::current();
        async_drop::async_drop(async move {
            for prepared in networks {
                let network = prepared.lease;
                match network.try_release().await {
                    Ok(true) => {}
                    Ok(false) => {
                        // Waiting here could block the caller runtime that owns
                        // the gate. Retain the lease until that runtime resumes.
                        runtime.spawn(async move {
                            if let Err(error) = network.release().await {
                                log::error!("Failed to release a prepared network: {error}");
                            }
                        });
                    }
                    Err(error) => log::error!("Failed to clean up a prepared network: {error}"),
                }
            }
        });
    }
}

/// Removes a created container on drop, unless disarmed.
///
/// Covers creation until the container's own cleanup takes over. For reusable
/// containers it stays armed until readiness and startup hooks finish, because
/// their normal `Drop` deliberately preserves the container.
struct CreatedContainerGuard {
    resource: Arc<ContainerResource>,
    armed: bool,
    #[cfg(feature = "reusable-containers")]
    reuse: Option<ReuseCoordinator>,
}

impl CreatedContainerGuard {
    fn new(
        resource: Arc<ContainerResource>,
        #[cfg(feature = "reusable-containers")] reuse: Option<ReuseCoordinator>,
    ) -> Self {
        Self {
            resource,
            armed: true,
            #[cfg(feature = "reusable-containers")]
            reuse,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreatedContainerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let resource = self.resource.clone();
        let id = resource.id().to_owned();
        if !resource.policy().remove_on_failed_start() {
            return;
        }
        #[cfg(feature = "reusable-containers")]
        let reuse = self.reuse.clone();

        let runtime = tokio::runtime::Handle::current();
        async_drop::async_drop(async move {
            log::trace!("Container {id} did not finish startup, cleaning up");
            let result = ContainerCleanup::for_resource(resource.clone())
                .remove_on_drop(runtime)
                .await;
            #[cfg(feature = "reusable-containers")]
            if !resource.container_present() {
                if let Some(reuse) = reuse {
                    if let Err(error) = reuse.clear_initialization(&id) {
                        log::error!("Failed to clear initialization state for {id}: {error}");
                    }
                }
            }
            if let Err(error) = result {
                log::error!("Failed to remove container with unfinished startup: {error}");
            }
        });
    }
}

#[async_trait]
/// Helper trait to start containers asynchronously.
///
/// ## Example
///
/// ```rust,no_run
/// use testcontainers::{core::{WaitFor, IntoContainerPort}, runners::AsyncRunner, GenericImage};
///
/// async fn test_redis() {
///     let container = GenericImage::new("redis", "7.2.4")
///         .with_exposed_port(6379.tcp())
///         .with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
///         .start()
///         .await;
/// }
/// ```
pub trait AsyncRunner<I: Image> {
    /// Starts the container and returns an instance of `ContainerAsync`.
    async fn start(self) -> Result<ContainerAsync<I>>;

    /// Pulls the image from the registry.
    /// Useful if you want to pull the image before starting the container.
    async fn pull_image(self) -> Result<ContainerRequest<I>>;
}

#[async_trait]
impl<T, I> AsyncRunner<I> for T
where
    T: Into<ContainerRequest<I>> + Send,
    I: Image,
{
    async fn start(self) -> Result<ContainerAsync<I>> {
        #[allow(unused_mut)]
        let mut container_req = self.into();
        container_req
            .networks
            .validate()
            .map_err(ClientError::from)?;

        #[cfg(all(feature = "reusable-containers", feature = "host-port-exposure"))]
        if container_req.reuse() != ReuseDirective::Never
            && container_req
                .host_port_exposures
                .as_ref()
                .is_some_and(|ports| !ports.is_empty())
        {
            return Err(ReuseError::UnsupportedHostExposure.into());
        }

        #[cfg(feature = "host-port-exposure")]
        let host_port_exposure = HostPortExposure::setup(&mut container_req).await?;

        let client = Client::lazy_client().await?;
        let cleanup_policy = CleanupPolicy::for_request(client.config.command(), &container_req);
        #[cfg(feature = "watchdog")]
        let _admission = crate::watchdog::admit(cleanup_policy)?;
        let mut create_options: Option<CreateContainerOptions> = None;

        let extra_hosts: Vec<_> = container_req
            .hosts()
            .map(|(key, value)| format!("{key}:{value}"))
            .collect();

        let labels = HashMap::<String, String>::from_iter(
            container_req
                .labels()
                .iter()
                .map(|(key, value)| (key.into(), value.into()))
                .chain([(
                    "org.testcontainers.managed-by".into(),
                    "testcontainers".into(),
                )])
                .filter(|(_, value): &(_, String)| !value.is_empty()),
        );

        let mut config = ContainerCreateBody {
            image: Some(container_req.descriptor()),
            labels: Some(labels),
            hostname: container_req.hostname().map(|h| h.to_string()),
            host_config: Some(HostConfig {
                privileged: Some(container_req.privileged()),
                extra_hosts: Some(extra_hosts),
                cgroupns_mode: container_req.cgroupns_mode().map(|mode| mode.into()),
                userns_mode: container_req.userns_mode().map(|v| v.to_string()),
                cap_add: container_req.cap_add().cloned(),
                cap_drop: container_req.cap_drop().cloned(),
                readonly_rootfs: Some(container_req.readonly_rootfs()),
                security_opt: container_req.security_opts().cloned(),
                ..Default::default()
            }),
            working_dir: container_req.working_dir().map(|dir| dir.to_string()),
            user: container_req.user().map(|user| user.to_string()),
            healthcheck: container_req
                .health_check()
                .map(|hc| hc.clone().into_health_config()),
            open_stdin: container_req.open_stdin,
            ..Default::default()
        };

        // shared memory
        if let Some(bytes) = container_req.shm_size() {
            config.host_config = config.host_config.map(|mut host_config| {
                host_config.shm_size = Some(bytes as i64);
                host_config
            });
        }

        container_req.networks.configure_network_mode(&mut config);

        let mut options_builder: Option<CreateContainerOptionsBuilder> = None;

        // name of the container
        if let Some(name) = container_req.container_name() {
            let options = CreateContainerOptionsBuilder::new().name(name);

            options_builder = Some(options);
        }

        // platform of the container
        if let Some(platform) = container_req.platform() {
            let options = options_builder.unwrap_or_default();
            options_builder = Some(options.platform(platform));
        } else {
            // set platform from global platform setting if available
            let options = options_builder.unwrap_or_default();
            options_builder = Some(options.platform(client.config.platform().unwrap_or_default()));
        }

        if let Some(options) = options_builder {
            create_options = Some(options.build());
        }

        // handle environment variables
        let envs: Vec<String> = container_req
            .env_vars()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        config.env = Some(envs);

        // mounts and volumes
        let mounts: Vec<_> = container_req.mounts().map(Into::into).collect();

        if !mounts.is_empty() {
            config.host_config = config.host_config.map(|mut host_config| {
                host_config.mounts = Some(mounts);
                host_config
            });
        }

        // entrypoint
        if let Some(entrypoint) = container_req.entrypoint() {
            config.entrypoint = Some(vec![entrypoint.to_string()]);
        }

        let is_container_networked = container_req
            .network()
            .map(|network| network.starts_with("container:"))
            .unwrap_or(false);

        // expose ports
        if !is_container_networked {
            let mapped_ports = container_req
                .ports()
                .map(|ports| ports.iter().map(|p| p.container_port).collect::<Vec<_>>())
                .unwrap_or_default();

            let ports_to_expose = container_req
                .expose_ports()
                .iter()
                .copied()
                .chain(mapped_ports)
                .map(|p| format!("{p}"))
                .collect();

            // exposed ports of the image + mapped ports
            config.exposed_ports = Some(ports_to_expose);
        }

        // ports
        if container_req.ports().is_some() {
            let empty: Vec<_> = Vec::new();
            let bindings = container_req.ports().unwrap_or(&empty).iter().map(|p| {
                (
                    format!("{}", p.container_port),
                    Some(vec![PortBinding {
                        host_ip: None,
                        host_port: Some(p.host_port.to_string()),
                    }]),
                )
            });

            config.host_config = config.host_config.map(|mut host_config| {
                host_config.port_bindings = Some(bindings.collect());
                host_config
            });
        } else if !is_container_networked {
            config.host_config = config.host_config.map(|mut host_config| {
                host_config.publish_all_ports = Some(true);
                host_config.port_bindings = Some(HashMap::new());
                host_config
            });
        }

        // resource ulimits
        if let Some(ulimits) = &container_req.ulimits {
            config.host_config = config.host_config.map(|mut host_config| {
                host_config.ulimits = Some(
                    ulimits
                        .iter()
                        .map(|ulimit| ResourcesUlimits {
                            name: ulimit.name.clone(),
                            soft: ulimit.soft,
                            hard: ulimit.hard,
                        })
                        .collect(),
                );
                host_config
            });
        }

        #[cfg(feature = "device-requests")]
        {
            // device requests
            if let Some(device_requests) = &container_req.device_requests {
                config.host_config = config.host_config.map(|mut host_config| {
                    host_config.device_requests = Some(device_requests.clone());
                    host_config
                });
            }
        }

        if let Some(modifier) = container_req.host_config_modifier() {
            config.host_config = config.host_config.map(|mut host_config| {
                modifier(&mut host_config);
                host_config
            });
        }

        // Select endpoint aliases after the modifier has chosen the effective primary network.
        let primary_network = config
            .host_config
            .as_ref()
            .and_then(|host| host.network_mode.clone());
        config.networking_config = container_req
            .networks
            .endpoint_config(primary_network.as_deref());

        let cmd: Vec<_> = container_req.cmd().map(|v| v.to_string()).collect();
        if !cmd.is_empty() {
            config.cmd = Some(cmd);
        }

        #[cfg(feature = "reusable-containers")]
        let mut reuse =
            ReuseRequest::prepare(&client, &container_req, &mut config, &mut create_options)
                .await?;
        #[cfg(feature = "reusable-containers")]
        if let Some(reuse) = &reuse {
            if let Some(existing) = reuse.find(&client).await? {
                return existing
                    .acquire(
                        client,
                        container_req,
                        #[cfg(feature = "host-port-exposure")]
                        host_port_exposure,
                    )
                    .await;
            }
        }

        #[cfg(feature = "reusable-containers")]
        let reuse_deadline = reuse.as_ref().map(ReuseRequest::deadline);
        #[cfg(not(feature = "reusable-containers"))]
        let reuse_deadline: Option<StartupDeadline> = None;

        let create = async {
            let mut prepared = NetworkPreparation::default();
            container_req
                .networks
                .resolve_into(&client, primary_network.as_deref(), &mut prepared.networks)
                .await?;

            // create the container with options
            let create_result = client
                .create_container(create_options.clone(), config.clone())
                .await;
            let container_id = match create_result {
                Ok(id) => Ok(id),
                Err(ClientError::CreateContainer(BollardError::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => {
                    client
                        .pull_image(
                            &container_req.descriptor(),
                            container_req.platform().clone(),
                        )
                        .await?;
                    client.create_container(create_options, config).await
                }
                res => res,
            }?;

            // removes the container again if starting it fails or times out
            let resource = ContainerResource::new(
                container_id.clone(),
                client.clone(),
                cleanup_policy,
                prepared.take_primary(),
            );
            #[cfg(feature = "reusable-containers")]
            if let Some(reuse) = &reuse {
                reuse.retain(resource.clone());
            }
            #[cfg(feature = "watchdog")]
            crate::watchdog::register(resource.clone(), false);
            let mut guard = CreatedContainerGuard::new(
                resource.clone(),
                #[cfg(feature = "reusable-containers")]
                reuse.as_ref().map(|reuse| reuse.coordinator().clone()),
            );

            #[cfg(feature = "reusable-containers")]
            crate::core::reuse::ReusableResources::reconcile_siblings(&resource);
            #[cfg(feature = "watchdog")]
            crate::watchdog::check_startup()?;

            #[cfg(feature = "reusable-containers")]
            if let Some(reuse) = &reuse {
                reuse.coordinator().begin_initialization(&container_id)?;
            }
            for network in container_req.networks.remaining(primary_network.as_deref()) {
                prepared.transfer(network.name(), &resource)?;
                client
                    .connect_network(network.name(), &container_id, network.aliases())
                    .await?;
            }

            #[cfg(feature = "reusable-containers")]
            if let Some(reuse) = &mut reuse {
                reuse.upload_copies(&client, &container_id).await?;
            } else {
                for source in container_req.copy_to_sources().collect::<Vec<_>>() {
                    client.copy_to_container(&container_id, source).await?;
                }
            }
            #[cfg(not(feature = "reusable-containers"))]
            for source in container_req.copy_to_sources().collect::<Vec<_>>() {
                client.copy_to_container(&container_id, source).await?;
            }

            let startup_timeout = container_req
                .startup_timeout()
                .unwrap_or(DEFAULT_STARTUP_TIMEOUT);

            #[cfg(feature = "reusable-containers")]
            let cleanup_until_ready = reuse.is_some();
            #[cfg(not(feature = "reusable-containers"))]
            let cleanup_until_ready = false;

            let initialize = async {
                client.start_container(&container_id).await?;
                // Normal handles own cleanup after start. Reusable handles skip cleanup,
                // so keep the guard until their complete initial setup succeeds.
                if !cleanup_until_ready {
                    guard.disarm();
                }

                let container = ContainerAsync::new(
                    resource,
                    container_req,
                    #[cfg(feature = "host-port-exposure")]
                    host_port_exposure,
                )
                .await?;

                let state = ContainerState::from_container(&container).await?;
                for cmd in container.image().exec_after_start_async(state).await? {
                    container.exec(cmd).await?;
                }
                #[cfg(feature = "reusable-containers")]
                if let Some(reuse) = &reuse {
                    reuse.coordinator().clear_initialization(container.id())?;
                }
                container.finish_startup()?;
                guard.disarm();

                Ok(container)
            };
            match reuse_deadline {
                Some(_) => initialize.await,
                None => {
                    StartupDeadline::new(startup_timeout)
                        .run(initialize)
                        .await?
                }
            }
        };
        match reuse_deadline {
            Some(deadline) => deadline.run(create).await?,
            None => create.await,
        }
    }

    async fn pull_image(self) -> Result<ContainerRequest<I>> {
        let container_req = self.into();
        let client = Client::lazy_client().await?;
        client
            .pull_image(
                &container_req.descriptor(),
                container_req.platform().clone(),
            )
            .await?;

        Ok(container_req)
    }
}

impl From<&Mount> for bollard::models::Mount {
    fn from(mount: &Mount) -> Self {
        let mount_type = match mount.mount_type() {
            MountType::Bind => bollard::models::MountType::BIND,
            MountType::Volume => bollard::models::MountType::VOLUME,
            MountType::Tmpfs => bollard::models::MountType::TMPFS,
        };

        let is_read_only = matches!(mount.access_mode(), AccessMode::ReadOnly);

        Self {
            target: mount.target().map(str::to_string),
            source: mount.source().map(str::to_string),
            typ: Some(mount_type),
            read_only: Some(is_read_only),
            tmpfs_options: mount
                .tmpfs_options()
                .map(|opts| bollard::models::MountTmpfsOptions {
                    size_bytes: opts.size_bytes,
                    mode: opts.mode,
                    options: None,
                }),
            ..Default::default()
        }
    }
}

impl From<CgroupnsMode> for HostConfigCgroupnsModeEnum {
    fn from(value: CgroupnsMode) -> Self {
        match value {
            CgroupnsMode::Host => Self::HOST,
            CgroupnsMode::Private => Self::PRIVATE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "reusable-containers")]
    use crate::{core::reuse::session_id, ReuseDirective};
    use crate::{
        core::{env, error::WaitContainerError, BuildImageOptions, IntoContainerPort, WaitFor},
        images::generic::GenericImage,
        runners::AsyncBuilder,
        GenericBuildableImage, ImageExt,
    };

    async fn get_server_image() -> GenericImage {
        let generic_image = GenericBuildableImage::new("simple_web_server", "latest")
            // "Dockerfile" is included already, so adding the build context directory is all what is needed
            .with_file(
                std::fs::canonicalize("../testimages/simple_web_server").unwrap(),
                ".",
            )
            .build_image_with(BuildImageOptions::new())
            .await
            .unwrap();
        generic_image.with_wait_for(WaitFor::message_on_stdout("server is ready"))
    }

    /// Test that all user-supplied labels are added to containers started by `AsyncRunner::start`
    #[tokio::test]
    async fn async_start_should_apply_expected_labels() -> anyhow::Result<()> {
        let mut labels = HashMap::from([
            ("foo".to_string(), "bar".to_string()),
            ("baz".to_string(), "qux".to_string()),
            // include a `managed-by` value to guard against future changes
            // inadvertently allowing users to override keys we rely on to
            // internally ensure sane and correct behavior
            (
                "org.testcontainers.managed-by".to_string(),
                "the-time-wizard".to_string(),
            ),
        ]);

        let image = GenericImage::new("testcontainers/helloworld", "1.3.0").with_labels(&labels);

        let container = {
            #[cfg(not(feature = "reusable-containers"))]
            {
                image
            }
            #[cfg(feature = "reusable-containers")]
            {
                image.with_reuse(ReuseDirective::CurrentSession)
            }
        }
        .start()
        .await?;

        let client = Client::lazy_client().await?;

        let container_labels = client
            .inspect(container.id())
            .await?
            .config
            .unwrap_or_default()
            .labels
            .unwrap_or_default();

        // the created labels and container labels shouldn't actually be identical, as the
        // `org.testcontainers.managed-by: testcontainers` label is always unconditionally
        // applied to all containers by `AsyncRunner::start`, with the value `testcontainers`
        // being applied *last* explicitly so that even user-supplied values of the
        // `org.testcontainers.managed-by` key will be overwritten
        assert_ne!(&labels, &container_labels);

        // If we add the expected `managed-by` value though, they should then match
        labels.insert(
            "org.testcontainers.managed-by".to_string(),
            "testcontainers".to_string(),
        );

        labels.insert("org.testcontainers".to_string(), "true".to_string());
        #[cfg(feature = "reusable-containers")]
        labels.extend([(
            "org.testcontainers.session-id".to_string(),
            session_id().to_string(),
        )]);
        #[cfg(feature = "reusable-containers")]
        {
            let fingerprint = container_labels
                .get("org.testcontainers.reuse.hash")
                .expect("reuse fingerprint");
            assert_eq!(fingerprint.len(), 64);
            assert!(fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()));
            labels.insert(
                "org.testcontainers.reuse.hash".to_owned(),
                fingerprint.clone(),
            );
            labels.insert(
                "org.testcontainers.reuse.version".to_owned(),
                "1".to_owned(),
            );
        }

        assert_eq!(labels, container_labels);

        container.rm().await.map_err(anyhow::Error::from)
    }

    #[tokio::test]
    async fn async_run_command_should_expose_all_ports_if_no_explicit_mapping_requested(
    ) -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        let container = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .start()
            .await?;

        let container_details = client.inspect(container.id()).await?;
        let publish_ports = container_details
            .host_config
            .expect("HostConfig")
            .publish_all_ports
            .expect("PublishAllPorts");
        assert!(publish_ports, "publish_all_ports must be `true`");
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_map_exposed_port() -> anyhow::Result<()> {
        let _ = pretty_env_logger::try_init();
        let image = get_server_image().await.with_exposed_port(5000.tcp());
        let container = image.start().await?;
        container
            .get_host_port_ipv4(5000.tcp())
            .await
            .expect("Port should be mapped");
        Ok(())
    }

    #[tokio::test]
    #[cfg(feature = "device-requests")]
    async fn async_run_command_should_request_gpu() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use tokio::io::AsyncReadExt as _;

        let _ = pretty_env_logger::try_init();

        // PRECONDITION: the host has GPU and NVIDIA drivers
        let host_has_gpu = std::process::Command::new("nvidia-smi")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !host_has_gpu {
            log::warn!("Host does not have GPU or NVIDIA drivers, context: https://www.nvidia.com/en-us/drivers/");
            return Ok(());
        }

        // PRECONDITION: Docker on host has NVIDIA runtime
        let client = bollard::Docker::connect_with_defaults()?;
        let info = client.info().await?;
        let has_nvidia_runtimes = info
            .runtimes
            .context("No runtimes found")?
            .iter()
            .any(|(key, _runtime)| key.contains("nvidia"));
        if !has_nvidia_runtimes {
            log::warn!("No Docker NVIDIA runtime installed, context: https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html");
            return Ok(());
        }

        // GIVEN: a container with a device request for GPU
        let device_request = bollard::models::DeviceRequest {
            driver: Some(String::from("nvidia")),
            count: Some(-1), // expose all
            capabilities: Some(vec![vec![String::from("gpu")]]),
            device_ids: None,
            options: None,
        };

        // The image must have nvidia drivers installed, so we don't use the simple server here
        let image = GenericImage::new("ubuntu", "24.04")
            .with_device_requests(vec![device_request])
            .with_cmd(["sleep", "infinity"]); // keep the container running to have time to run the command
        let container = image.start().await?;

        // WHEN: `nvidia-smi` command is executed
        let mut result = container
            .exec(crate::core::ExecCommand::new(["nvidia-smi"]))
            .await?;

        // THEN: the output contains the expected "NVIDIA-SMI" string
        let mut output: String = String::new();
        let mut stdout = result.stdout();
        stdout.read_to_string(&mut output).await?;

        assert!(
            output.contains("NVIDIA-SMI"),
            "Could not access NVIDIA System Management Interface"
        );

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_run_command_should_map_exposed_port_udp_sctp() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        let _ = pretty_env_logger::try_init();

        let udp_port = 1000.udp();
        let sctp_port = 2000.sctp();

        let generic_server = get_server_image()
            .await
            // Explicitly expose the port, which otherwise would not be available.
            .with_exposed_port(udp_port)
            .with_exposed_port(sctp_port);

        let container = generic_server.start().await?;

        let container_details = client.inspect(container.id()).await?;

        let current_ports_map = container_details
            .network_settings
            .expect("network_settings")
            .ports
            .expect("ports");

        let mut current_ports = current_ports_map.keys().collect::<Vec<&String>>();

        current_ports.sort();

        let mut expected_ports: Vec<&String> = Vec::new();

        let tcp_expected_port = &String::from("80/tcp");
        let sctp_expected_port = &String::from("2000/sctp");
        let udp_expected_port = &String::from("1000/udp");

        expected_ports.push(udp_expected_port);
        expected_ports.push(sctp_expected_port);
        expected_ports.push(tcp_expected_port);

        assert!(
            expected_ports
                .iter()
                .all(|port| current_ports.contains(port)),
            "exposed ports: {current_ports:?} doesn't contain all expected ports: {expected_ports:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_expose_only_requested_ports() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image
            .with_mapped_port(123, 456.tcp())
            .with_mapped_port(555, 888.tcp())
            .start()
            .await?;

        let container_details = client.inspect(container.id()).await?;

        let port_bindings = container_details
            .host_config
            .expect("HostConfig")
            .port_bindings
            .expect("PortBindings");
        assert!(
            port_bindings.contains_key("456/tcp"),
            "port 456/tcp must be mapped"
        );
        assert!(
            port_bindings.contains_key("888/tcp"),
            "port 888/tcp must be mapped"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_run_command_should_map_ports_udp_sctp() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        let _ = pretty_env_logger::try_init();

        let udp_port = 1000;
        let sctp_port = 2000;

        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image
            .with_mapped_port(123, udp_port.udp())
            .with_mapped_port(555, sctp_port.sctp())
            .start()
            .await?;

        let container_details = client.inspect(container.id()).await?;

        let current_ports_map = container_details
            .host_config
            .expect("HostConfig")
            .port_bindings
            .expect("ports");

        let mut current_ports = current_ports_map.keys().collect::<Vec<&String>>();

        current_ports.sort();

        let mut expected_ports: Vec<&String> = Vec::new();

        let sctp_expected_port = &String::from("2000/sctp");
        let udp_expected_port = &String::from("1000/udp");

        expected_ports.push(udp_expected_port);
        expected_ports.push(sctp_expected_port);

        assert_eq!(current_ports, expected_ports);

        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_include_network() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image.with_network("awesome-net-1").start().await?;

        let container_details = client.inspect(container.id()).await?;
        let networks = container_details
            .network_settings
            .expect("NetworkSettings")
            .networks
            .expect("Networks");

        assert!(
            networks.contains_key("awesome-net-1"),
            "Networks is {networks:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_include_name() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image
            .with_container_name("async_hello_container")
            .start()
            .await?;

        let container_details = client.inspect(container.id()).await?;
        let container_name = container_details.name.expect("Name");
        assert!(container_name.ends_with("async_hello_container"));
        Ok(())
    }

    #[tokio::test]
    async fn async_should_create_network_if_image_needs_it_and_drop_it_in_the_end(
    ) -> anyhow::Result<()> {
        let hello_world = GenericImage::new("testcontainers/helloworld", "1.3.0");

        {
            let client = Client::lazy_client().await?;
            assert!(!client.network_exists("awesome-net-2").await?);

            // creating the first container creates the network
            let _container1 = hello_world
                .clone()
                .with_network("awesome-net-2")
                .start()
                .await;

            // creating a 2nd container doesn't fail because check if the network exists already
            let _container2 = hello_world.with_network("awesome-net-2").start().await;

            assert!(client.network_exists("awesome-net-2").await?);
        }

        // containers have been dropped, should clean up networks
        tokio::time::sleep(Duration::from_secs(1)).await;
        let client = Client::lazy_client().await?;
        assert!(!client.network_exists("awesome-net-2").await?);
        Ok(())
    }

    #[tokio::test]
    async fn async_should_rely_on_network_mode_when_network_is_provided_and_settings_bridge_empty(
    ) -> anyhow::Result<()> {
        let web_server = get_server_image().await.with_wait_for(WaitFor::seconds(1));

        let container = web_server.clone().with_network("bridge").start().await?;

        assert!(
            !container
                .get_bridge_ip_address()
                .await?
                .to_string()
                .is_empty(),
            "Bridge IP address must not be empty"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_should_return_error_when_non_bridged_network_selected() -> anyhow::Result<()> {
        let web_server = get_server_image().await.with_wait_for(WaitFor::seconds(1));

        let container = web_server.clone().with_network("host").start().await?;

        let res = container.get_bridge_ip_address().await;
        assert!(
            res.is_err(),
            "Getting bridge IP address should fail due to network mode"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_set_shared_memory_size() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image.with_shm_size(1_000_000).start().await?;

        let container_details = client.inspect(container.id()).await?;
        let shm_size = container_details
            .host_config
            .expect("HostConfig")
            .shm_size
            .expect("ShmSize");

        assert_eq!(shm_size, 1_000_000);
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_include_privileged() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image.with_privileged(true).start().await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let privileged = container_details
            .host_config
            .expect("HostConfig")
            .privileged
            .expect("Privileged");
        assert!(privileged, "privileged must be `true`");
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_have_cap_add() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let expected_capability = "NET_ADMIN";
        let container = image
            .with_cap_add(expected_capability.to_string())
            .start()
            .await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let capabilities = container_details
            .host_config
            .expect("HostConfig")
            .cap_add
            .expect("CapAdd");

        assert_eq!(
            expected_capability,
            capabilities.first().expect("No capabilities added"),
            "cap_add must contain {expected_capability}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_have_cap_drop() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let expected_capability = "AUDIT_WRITE";
        let container = image
            .with_cap_drop(expected_capability.to_string())
            .start()
            .await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let capabilities = container_details
            .host_config
            .expect("HostConfig")
            .cap_drop
            .expect("CapAdd");

        assert_eq!(
            expected_capability,
            capabilities.first().expect("No capabilities dropped"),
            "cap_drop must contain {expected_capability}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_include_ulimits() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image.with_ulimit("nofile", 123, Some(456)).start().await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let ulimits = container_details
            .host_config
            .expect("HostConfig")
            .ulimits
            .expect("Privileged");

        assert_eq!(ulimits.len(), 1);
        assert_eq!(ulimits[0].name, Some("nofile".into()));
        assert_eq!(ulimits[0].soft, Some(123));
        assert_eq!(ulimits[0].hard, Some(456));
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_have_host_cgroupns_mode() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image.with_cgroupns_mode(CgroupnsMode::Host).start().await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let cgroupns_mode = container_details
            .host_config
            .expect("HostConfig")
            .cgroupns_mode
            .expect("CgroupnsMode");

        assert_eq!(
            HostConfigCgroupnsModeEnum::HOST,
            cgroupns_mode,
            "cgroupns mode must be `host`"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_have_private_cgroupns_mode() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image
            .with_cgroupns_mode(CgroupnsMode::Private)
            .start()
            .await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let cgroupns_mode = container_details
            .host_config
            .expect("HostConfig")
            .cgroupns_mode
            .expect("CgroupnsMode");

        assert_eq!(
            HostConfigCgroupnsModeEnum::PRIVATE,
            cgroupns_mode,
            "cgroupns mode must be `private`"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_have_host_userns_mode() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.3.0");
        let container = image.with_userns_mode("host").start().await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let userns_mode = container_details
            .host_config
            .expect("HostConfig")
            .userns_mode
            .expect("UsernsMode");
        assert_eq!("host", userns_mode, "userns mode must be `host`");
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_have_working_dir() -> anyhow::Result<()> {
        let image = GenericImage::new("testcontainers/helloworld", "1.2.0");
        let expected_working_dir = "/foo";
        let container = image.with_working_dir(expected_working_dir).start().await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let working_dir = container_details
            .config
            .expect("ContainerConfig")
            .working_dir
            .expect("WorkingDir");
        assert_eq!(
            expected_working_dir, &working_dir,
            "working dir must be `foo`"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_run_command_should_have_user() -> anyhow::Result<()> {
        let image = get_server_image().await;
        let expected_user = "root";
        let container = image.with_user(expected_user).start().await?;

        let client = Client::lazy_client().await?;
        let container_details = client.inspect(container.id()).await?;

        let user = container_details
            .config
            .expect("ContainerConfig")
            .user
            .expect("User");
        assert_eq!(expected_user, &user, "user must be `root`");
        Ok(())
    }

    #[tokio::test]
    async fn async_start_should_remove_container_on_startup_timeout() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        // with `TESTCONTAINERS_COMMAND=keep`, the container is meant to stay
        if client.config.command() != env::Command::Remove {
            return Ok(());
        }
        let test_name = format!("startup-timeout-{}", std::process::id());

        let result = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_label("test-name", &test_name)
            // expires while the container is being started
            .with_startup_timeout(Duration::from_millis(1))
            .start()
            .await;

        // remove what was left behind first, so that a failing test does not leak it
        let leftovers = client
            .list_containers_by_label("test-name", &test_name)
            .await?;
        for container in &leftovers {
            client
                .rm(container.id.as_deref().unwrap_or_default())
                .await?;
        }

        assert!(
            matches!(
                result,
                Err(crate::TestcontainersError::WaitContainer(
                    WaitContainerError::StartupTimeout
                ))
            ),
            "start must time out"
        );
        assert!(
            leftovers.is_empty(),
            "containers left behind: {leftovers:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_start_should_remove_container_that_fails_to_start() -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        // with `TESTCONTAINERS_COMMAND=keep`, the container is meant to stay
        if client.config.command() != env::Command::Remove {
            return Ok(());
        }
        let test_name = format!("failed-start-{}", std::process::id());

        let result = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_entrypoint("/does-not-exist")
            .with_label("test-name", &test_name)
            .start()
            .await;

        // remove what was left behind first, so that a failing test does not leak it
        let leftovers = client
            .list_containers_by_label("test-name", &test_name)
            .await?;
        for container in &leftovers {
            client
                .rm(container.id.as_deref().unwrap_or_default())
                .await?;
        }

        assert!(result.is_err(), "start must fail");
        assert!(
            leftovers.is_empty(),
            "containers left behind: {leftovers:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_start_should_remove_container_on_startup_timeout_while_waiting_until_ready(
    ) -> anyhow::Result<()> {
        let client = Client::lazy_client().await?;
        // with `TESTCONTAINERS_COMMAND=keep`, the container is meant to stay
        if client.config.command() != env::Command::Remove {
            return Ok(());
        }
        let test_name = format!("ready-timeout-{}", std::process::id());

        let request = GenericImage::new("testcontainers/helloworld", "1.3.0")
            // never becomes ready, so the timeout expires while the container is already started
            .with_wait_for(WaitFor::message_on_stdout("this message is never printed"))
            .with_label("test-name", &test_name)
            .with_startup_timeout(Duration::from_secs(3));
        #[cfg(feature = "reusable-containers")]
        let request = request.with_reuse(ReuseDirective::CurrentSession);
        let result = request.start().await;

        // remove what was left behind first, so that a failing test does not leak it
        let leftovers = client
            .list_containers_by_label("test-name", &test_name)
            .await?;
        for container in &leftovers {
            client
                .rm(container.id.as_deref().unwrap_or_default())
                .await?;
        }

        assert!(
            matches!(
                result,
                Err(crate::TestcontainersError::WaitContainer(
                    WaitContainerError::StartupTimeout
                ))
            ),
            "start must time out"
        );
        assert!(
            leftovers.is_empty(),
            "containers left behind: {leftovers:?}"
        );
        Ok(())
    }

    #[cfg(feature = "reusable-containers")]
    #[tokio::test]
    async fn cancelled_async_hook_does_not_leave_a_reusable_container() -> anyhow::Result<()> {
        use crate::core::{ExecCommand, ImageSelection};

        #[derive(Debug)]
        struct PendingSetup(Arc<tokio::sync::Notify>);

        impl Image for PendingSetup {
            fn name(&self) -> &str {
                "alpine"
            }
            fn image_selection(&self) -> ImageSelection {
                ImageSelection::from_tag("3.19")
            }
            fn ready_conditions(&self) -> Vec<WaitFor> {
                Vec::new()
            }
            fn cmd(&self) -> impl IntoIterator<Item = impl Into<std::borrow::Cow<'_, str>>> {
                ["sleep", "60"]
            }
            async fn exec_after_start_async(
                &self,
                _state: ContainerState,
            ) -> Result<Vec<ExecCommand>> {
                self.0.notify_one();
                std::future::pending().await
            }
        }

        let client = Client::lazy_client().await?;
        if client.config.command() != env::Command::Remove {
            return Ok(());
        }
        let label = format!("cancelled-async-hook-{}", std::process::id());
        assert!(
            !client.network_exists(&label).await?,
            "test network already exists"
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let request = PendingSetup(entered.clone())
            .with_label("test-name", &label)
            .with_network(label.clone())
            .with_reuse(ReuseDirective::CurrentSession)
            .pull_image()
            .await?;

        let cancellation = tokio::time::timeout(Duration::from_secs(30), async {
            let startup = request.start();
            tokio::pin!(startup);
            tokio::select! {
                result = &mut startup => panic!("pending hook unexpectedly finished: {result:?}"),
                () = entered.notified() => {}
            }
            // Dropping this startup future cancels a hook after it has been entered.
        })
        .await;

        let leftovers = client.list_containers_by_label("test-name", &label).await?;
        for container in &leftovers {
            client
                .rm(container.id.as_deref().unwrap_or_default())
                .await?;
        }
        let network_exists = client.network_exists(&label).await?;
        if network_exists {
            client.remove_network(&label).await?;
        }
        cancellation?;
        assert!(!network_exists, "managed network was left behind");
        assert!(
            leftovers.is_empty(),
            "unfinished reusable containers: {leftovers:?}"
        );
        Ok(())
    }

    #[cfg(feature = "reusable-containers")]
    #[tokio::test]
    async fn async_start_should_reuse_stopped_container() -> anyhow::Result<()> {
        use crate::ReuseDirective;

        let client = Client::lazy_client().await?;
        let container_name = format!("test-reuse-stopped-{}", std::process::id());

        let container1 = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_container_name(&container_name)
            .with_reuse(ReuseDirective::Always)
            .start()
            .await?;
        let container_id_1 = container1.id().to_string();

        assert!(
            client.container_is_running(&container_id_1).await?,
            "Container should be running after start"
        );

        container1.stop().await?;
        assert!(
            !client.container_is_running(&container_id_1).await?,
            "Container should be stopped after stop()"
        );

        let container2 = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_container_name(&container_name)
            .with_reuse(ReuseDirective::Always)
            .start()
            .await?;
        let container_id_2 = container2.id().to_string();

        assert_eq!(
            container_id_1, container_id_2,
            "Should reuse the same container ID"
        );
        assert!(
            client.container_is_running(&container_id_2).await?,
            "Container should be running after restart"
        );
        container2.rm().await.map_err(anyhow::Error::from)
    }

    #[cfg(feature = "reusable-containers")]
    #[tokio::test]
    async fn async_start_should_reuse_legacy_container_without_standard_label() -> anyhow::Result<()>
    {
        use crate::ReuseDirective;

        let client = Client::lazy_client().await?;
        let container_name = format!("test-reuse-legacy-{}", std::process::id());

        // Simulate a reusable container created before `org.testcontainers=true`
        // existed: overriding the label with an empty value drops it from the
        // created container, like pre-upgrade versions did.
        let container1 = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_container_name(&container_name)
            .with_reuse(ReuseDirective::Always)
            .with_label("org.testcontainers", "")
            .start()
            .await?;
        let container_id_1 = container1.id().to_string();

        container1.stop().await?;

        // A current-version request (with the standard label) must still find
        // and reuse the legacy container instead of failing with a 409 name
        // conflict on create.
        let container2 = GenericImage::new("testcontainers/helloworld", "1.3.0")
            .with_container_name(&container_name)
            .with_reuse(ReuseDirective::Always)
            .start()
            .await?;
        let container_id_2 = container2.id().to_string();

        assert_eq!(
            container_id_1, container_id_2,
            "Should reuse the legacy container ID"
        );
        assert!(
            client.container_is_running(&container_id_2).await?,
            "Container should be running after restart"
        );
        container2.rm().await.map_err(anyhow::Error::from)
    }

    #[cfg(feature = "reusable-containers")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rollback_clears_initialization_after_network_cleanup_failure() {
        use crate::{
            core::cleanup::CleanupPolicy,
            test_support::{Response, TestDocker},
        };
        let docker = TestDocker::new(|request| async move {
            if request.path.ends_with("/networks") {
                return Response::new(200, "[]");
            }
            if request.path.ends_with("/networks/create") {
                return Response::new(201, r#"{"Id":"rollback-network","Warning":""}"#);
            }
            if request.path.contains("/networks/") {
                return Response::new(500, r#"{"message":"network failure"}"#);
            }
            assert_eq!(request.method, "DELETE");
            Response::new(204, "")
        })
        .await;
        let network = NetworkLease::acquire("rollback-network", docker.client.clone())
            .await
            .unwrap()
            .unwrap();
        let resource = ContainerResource::new(
            "rollback-id".to_owned(),
            docker.client.clone(),
            CleanupPolicy::Persistent,
            vec![Arc::new(network)],
        );
        let coordinator = ReuseCoordinator::new(docker.client.endpoint());
        coordinator.begin_initialization(resource.id()).unwrap();
        drop(CreatedContainerGuard::new(
            resource.clone(),
            Some(coordinator.clone()),
        ));
        assert!(!resource.container_present());
        coordinator.ensure_initialized(resource.id()).unwrap();
    }
}
