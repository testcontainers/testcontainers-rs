use std::{borrow::Cow, fmt::Debug, future::Future, net::SocketAddr};

pub use exec::ExecCommand;
pub use image_ext::ImageExt;
#[cfg(feature = "reusable-containers")]
pub use image_ext::ReuseDirective;
use url::Host;

use crate::{
    core::{
        copy::CopyToContainer,
        error::Result,
        mounts::Mount,
        ports::{ContainerPort, Ports},
        EndpointError, WaitFor,
    },
    ContainerAsync, TestcontainersError,
};

mod reference;
pub use reference::{ImageReference, ImageSelection, ParseImageReferenceError};

mod exec;
mod image_ext;

/// Represents a docker image.
///
/// Implementations are required to implement Default. The default instance of an [`Image`]
/// should have a meaningful configuration! It should be possible to [`run`][docker_run] the default
/// instance of an Image and get back a working container!
///
/// [`Image`]: trait.Image.html
/// [docker_run]: trait.Docker.html#tymethod.run
pub trait Image
where
    Self: Sized + Sync + Send,
{
    /// Repository of the image, including any explicit registry and port.
    fn name(&self) -> &str;

    /// Default image content selection. Every image must explicitly choose a tag,
    /// digest, or tag+digest; requests can replace this entire selection.
    ///
    /// There is no implicit `latest` selection:
    ///
    /// ```compile_fail,E0046
    /// use testcontainers::{Image, core::WaitFor};
    /// struct MissingSelection;
    /// impl Image for MissingSelection {
    ///     fn name(&self) -> &str { "redis" }
    ///     fn ready_conditions(&self) -> Vec<WaitFor> { vec![] }
    /// }
    /// ```
    fn image_selection(&self) -> ImageSelection;

    /// Returns a list of conditions that need to be met before a started container is considered ready.
    ///
    /// This method is the **🍞 and butter** of the whole testcontainers library. Containers are
    /// rarely instantly available as soon as they are started. Most of them take some time to boot
    /// up.
    ///
    /// The conditions returned from this method are evaluated **in the order** they are returned. Therefore
    /// you most likely want to start with a [`WaitFor::Log`] or [`WaitFor::Http`].
    fn ready_conditions(&self) -> Vec<WaitFor>;

    /// Returns the environment variables that needs to be set when a container is created.
    fn env_vars(
        &self,
    ) -> impl IntoIterator<Item = (impl Into<Cow<'_, str>>, impl Into<Cow<'_, str>>)> {
        std::iter::empty::<(String, String)>()
    }

    /// Returns the mounts that needs to be created when a container is created.
    fn mounts(&self) -> impl IntoIterator<Item = &Mount> {
        std::iter::empty()
    }

    /// Returns the files to be copied into the container at startup.
    fn copy_to_sources(&self) -> impl IntoIterator<Item = &CopyToContainer> {
        std::iter::empty()
    }

    /// Returns the [entrypoint](`https://docs.docker.com/reference/dockerfile/#entrypoint`) this image needs to be created with.
    fn entrypoint(&self) -> Option<&str> {
        None
    }

    /// Returns the [`CMD`](https://docs.docker.com/reference/dockerfile/#cmd) this image needs to be created with.
    fn cmd(&self) -> impl IntoIterator<Item = impl Into<Cow<'_, str>>> {
        std::iter::empty::<String>()
    }

    /// Returns the ports that needs to be exposed when a container is created.
    ///
    /// This method is useful when there is a need to expose some ports, but there is
    /// no `EXPOSE` instruction in the Dockerfile of an image.
    fn expose_ports(&self) -> &[ContainerPort] {
        &[]
    }

    /// Returns the commands that needs to be executed after a container is started i.e. commands
    /// to be run in a running container.
    ///
    /// Notice, that you can return an error from this method, for example if container's state is unexpected.
    /// In this case, you can use `TestcontainersError::other` to wrap an arbitrary error.
    ///
    /// This method is useful when certain re-configuration is required after the start
    /// of container for the container to be considered ready for use in tests.
    ///
    /// With reuse enabled, startup hooks run on initial creation and when a
    /// stopped container is restarted. Acquiring an already running container
    /// does not repeat them. Hook behavior is not part of the reuse fingerprint;
    /// version custom initialization with a user label when needed.
    #[allow(unused_variables)]
    fn exec_after_start(&self, cs: ContainerState) -> Result<Vec<ExecCommand>> {
        Ok(Default::default())
    }

    /// Asynchronous variant of [`Self::exec_after_start`].
    ///
    /// The runner calls this hook after startup. By default it delegates to the
    /// synchronous hook, so existing implementations keep their behavior. Override
    /// this variant when preparing commands requires asynchronous work, such as
    /// resolving [`ContainerState::endpoint`]. Override only one of the two hooks.
    /// The same reuse behavior as [`Self::exec_after_start`] applies.
    fn exec_after_start_async(
        &self,
        cs: ContainerState,
    ) -> impl Future<Output = Result<Vec<ExecCommand>>> + Send {
        std::future::ready(self.exec_after_start(cs))
    }

    /// Returns commands that will be executed after the container has started, but before the
    /// [Image::ready_conditions] are awaited for.
    ///
    /// Use this when you, e.g., need to configure something based on the container's ports and host
    /// (for example an application that needs to know its own address).
    /// With reuse enabled, this runs for initial creation and restarts, but not
    /// when acquiring an already running container. Hook behavior is not part of
    /// the reuse fingerprint; use a user label to version custom initialization.
    #[allow(unused_variables)]
    fn exec_before_ready(&self, cs: ContainerState) -> Result<Vec<ExecCommand>> {
        Ok(Default::default())
    }
}

#[derive(Debug)]
pub struct ContainerState {
    id: String,
    host: Host,
    ports: Ports,
}

impl ContainerState {
    pub async fn from_container<I>(container: &ContainerAsync<I>) -> Result<Self>
    where
        I: Image,
    {
        Self::from_raw(container).await
    }

    pub(crate) async fn from_raw(
        container: &crate::core::containers::async_container::raw::RawContainer,
    ) -> Result<Self> {
        Ok(Self {
            id: container.id().into(),
            host: container.get_host().await?,
            ports: container.ports().await?,
        })
    }

    pub fn host(&self) -> &Host {
        &self.host
    }

    /// Returns all port mappings captured in this startup snapshot.
    pub fn ports(&self) -> &Ports {
        &self.ports
    }

    /// Returns a concrete IP address and mapped port for the test process.
    ///
    /// Resolves this snapshot's hostname on demand. Prefers IPv4 when an IPv4
    /// address and binding exist, otherwise uses IPv6. Does not probe connectivity.
    /// Can be used from [`Image::exec_after_start_async`] to configure advertised addresses.
    pub async fn endpoint(
        &self,
        internal_port: impl Into<ContainerPort>,
    ) -> std::result::Result<SocketAddr, EndpointError> {
        self.ports
            .endpoint_for(&self.host, internal_port.into())
            .await
    }

    /// Returns the host port for the given internal container's port (`IPv4`).
    ///
    /// Results in an error ([`TestcontainersError::PortNotExposed`]) if the port is not exposed.
    pub fn host_port_ipv4(&self, internal_port: ContainerPort) -> Result<u16> {
        self.ports
            .map_to_host_port_ipv4(internal_port)
            .ok_or_else(|| TestcontainersError::PortNotExposed {
                id: self.id.clone(),
                port: internal_port,
            })
    }

    /// Returns the host port for the given internal container's port (`IPv6`).
    ///
    /// Results in an error ([`TestcontainersError::PortNotExposed`]) if the port is not exposed.
    pub fn host_port_ipv6(&self, internal_port: ContainerPort) -> Result<u16> {
        self.ports
            .map_to_host_port_ipv6(internal_port)
            .ok_or_else(|| TestcontainersError::PortNotExposed {
                id: self.id.clone(),
                port: internal_port,
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[derive(Debug, Default)]
    struct LegacyHook {
        invoked: AtomicBool,
    }

    impl Image for LegacyHook {
        fn name(&self) -> &str {
            "legacy-hook"
        }

        fn image_selection(&self) -> ImageSelection {
            ImageSelection::from_tag("test")
        }

        fn ready_conditions(&self) -> Vec<WaitFor> {
            Vec::new()
        }

        fn exec_after_start(&self, _state: ContainerState) -> Result<Vec<ExecCommand>> {
            self.invoked.store(true, Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn async_hook_delegates_to_existing_sync_implementation() {
        let image = LegacyHook::default();
        let state = ContainerState {
            id: "test".into(),
            host: Host::Domain("unresolvable.invalid".into()),
            ports: Ports::default(),
        };
        image.exec_after_start_async(state).await.unwrap();
        assert!(image.invoked.load(Ordering::SeqCst));
    }
}
