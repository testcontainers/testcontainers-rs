use testcontainers::{
    core::{
        client::{docker_client_instance, ClientError},
        CmdWaitFor, ExecCommand, NetworkConfigurationError,
    },
    runners::AsyncRunner,
    ContainerAsync, GenericImage, ImageExt, NetworkAttachment, TestcontainersError,
};

#[test]
fn replacement_and_addition_have_explicit_semantics() {
    let request = GenericImage::new("alpine", "3")
        .with_network(("backend", ["db"]))
        .add_network(("backend", ["db", "postgres"]))
        .add_network("monitoring");
    assert_eq!(request.networks().len(), 2);
    assert_eq!(request.networks()[0].aliases(), &["db", "postgres"]);
    let request = request.with_networks([("other", ["one"]), ("other", ["two"])]);
    assert_eq!(request.networks().len(), 1);
    assert_eq!(request.networks()[0].aliases(), &["one", "two"]);
    let request = request.add_network("second").with_network("replacement");
    assert_eq!(request.networks(), &[NetworkAttachment::new("replacement")]);
    assert!(request
        .with_networks(Vec::<NetworkAttachment>::new())
        .networks()
        .is_empty());
}

#[test]
fn shared_names_do_not_share_aliases_and_configuration_survives_image_changes() {
    let first = GenericImage::new("alpine", "3").with_network(("shared", ["first"]));
    let second = GenericImage::new("alpine", "3")
        .with_network("shared")
        .configure_image(|image| image.with_entrypoint("sh"));
    assert_eq!(first.networks()[0].aliases(), &["first"]);
    assert!(second.networks()[0].aliases().is_empty());
}

#[tokio::test]
async fn invalid_network_configuration_fails_before_start() {
    for attachment in [
        NetworkAttachment::new("host"),
        NetworkAttachment::new("none"),
        NetworkAttachment::new("bridge"),
        NetworkAttachment::new("default"),
        NetworkAttachment::new("container:other"),
    ] {
        let result = GenericImage::new("unused-invalid-image", "missing")
            .with_network(attachment.with_alias("db"))
            .start()
            .await;
        assert!(matches!(
            result,
            Err(TestcontainersError::Client(
                ClientError::NetworkConfiguration(NetworkConfigurationError::UnsupportedAliases(_))
            ))
        ));
    }
    let result = GenericImage::new("unused-invalid-image", "missing")
        .with_network("host")
        .add_network("another")
        .start()
        .await;
    assert!(matches!(
        result,
        Err(TestcontainersError::Client(
            ClientError::NetworkConfiguration(NetworkConfigurationError::MixedMode(_))
        ))
    ));
}

fn network_name(prefix: &str) -> String {
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "tc-{prefix}-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
fn sleeper() -> testcontainers::ContainerRequest<GenericImage> {
    GenericImage::new("alpine", "3").with_cmd(["sleep", "120"])
}

async fn lookup(container: &ContainerAsync<GenericImage>, alias: &str) -> anyhow::Result<bool> {
    let result = container
        .exec(
            ExecCommand::new(["ping", "-c", "1", "-W", "1", alias])
                .with_cmd_ready_condition(CmdWaitFor::exit()),
        )
        .await?;
    Ok(result.exit_code().await? == Some(0))
}

#[tokio::test]
async fn aliases_are_scoped_to_each_network_and_all_networks_are_kept_alive() -> anyhow::Result<()>
{
    let a = network_name("a");
    let b = network_name("b");
    let server = sleeper()
        .with_network((&a, ["database", "postgres"]))
        .add_network((&b, ["metrics"]))
        .with_hostname("uts-only")
        .start()
        .await?;
    let peer_a = sleeper().with_network(&a).start().await?;
    let peer_b = sleeper().with_network(&b).start().await?;
    assert!(lookup(&peer_a, "database").await?);
    assert!(lookup(&peer_a, "postgres").await?);
    assert!(!lookup(&peer_a, "metrics").await?);
    assert!(lookup(&peer_b, "metrics").await?);
    assert!(!lookup(&peer_b, "database").await?);
    let docker = docker_client_instance().await?;
    let inspect = docker
        .inspect_container(
            server.id(),
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await?;
    let endpoints = inspect.network_settings.unwrap().networks.unwrap();
    assert!(!endpoints[&a]
        .aliases
        .as_ref()
        .unwrap()
        .iter()
        .any(|a| a == "uts-only"));
    server.rm().await?;
    assert!(docker
        .inspect_network(&a, None::<bollard::query_parameters::InspectNetworkOptions>)
        .await
        .is_ok());
    assert!(docker
        .inspect_network(&b, None::<bollard::query_parameters::InspectNetworkOptions>)
        .await
        .is_ok());
    peer_a.rm().await?;
    peer_b.rm().await?;
    assert!(docker
        .inspect_network(&a, None::<bollard::query_parameters::InspectNetworkOptions>)
        .await
        .is_err());
    assert!(docker
        .inspect_network(&b, None::<bollard::query_parameters::InspectNetworkOptions>)
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
async fn externally_created_network_is_not_removed() -> anyhow::Result<()> {
    let docker = docker_client_instance().await?;
    let name = network_name("external");
    docker
        .create_network(bollard::models::NetworkCreateRequest {
            name: name.clone(),
            ..Default::default()
        })
        .await?;
    let result = sleeper()
        .with_network((&name, ["external-db"]))
        .start()
        .await;
    match result {
        Ok(container) => container.rm().await?,
        Err(error) => {
            docker.remove_network(&name).await?;
            return Err(error.into());
        }
    }
    let exists = docker
        .inspect_network(
            &name,
            None::<bollard::query_parameters::InspectNetworkOptions>,
        )
        .await
        .is_ok();
    docker.remove_network(&name).await?;
    assert!(exists);
    Ok(())
}

#[tokio::test]
async fn failed_start_cleans_all_created_networks() -> anyhow::Result<()> {
    let a = network_name("failed-a");
    let b = network_name("failed-b");
    let result = GenericImage::new("alpine", "3")
        .with_entrypoint("/does-not-exist")
        .with_networks([&a, &b])
        .start()
        .await;
    assert!(result.is_err());
    let docker = docker_client_instance().await?;
    for name in [&a, &b] {
        assert!(docker
            .inspect_network(
                name,
                None::<bollard::query_parameters::InspectNetworkOptions>
            )
            .await
            .is_err());
    }
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn reuse_checks_every_network_and_required_alias_without_rewiring() -> anyhow::Result<()> {
    use testcontainers::ReuseDirective;
    let a = network_name("reuse-a");
    let b = network_name("reuse-b");
    let label = network_name("reuse-label");
    let original = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["metrics", "extra"]))
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await?;
    let reused = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["metrics"]))
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await?;
    assert_eq!(original.id(), reused.id());
    let failed = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["missing"]))
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await;
    let failed_network = sleeper()
        .with_network((&a, ["db"]))
        .add_network("nonexistent-reuse-network")
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await;
    original.rm().await?;
    drop(reused);
    assert!(matches!(
        failed,
        Err(TestcontainersError::Client(ClientError::NetworkReuse(_)))
    ));
    assert!(matches!(
        failed_network,
        Err(TestcontainersError::Client(ClientError::NetworkReuse(_)))
    ));
    Ok(())
}

#[tokio::test]
async fn legacy_modes_do_not_create_named_networks() -> anyhow::Result<()> {
    for mode in ["default", "bridge", "none"] {
        let container = sleeper().with_network(mode).start().await?;
        assert!(container.is_running().await?);
        container.rm().await?;
    }
    let original = sleeper().start().await?;
    let shared = sleeper()
        .with_network(format!("container:{}", original.id()))
        .start()
        .await?;
    assert!(shared.is_running().await?);
    shared.rm().await?;
    original.rm().await?;
    Ok(())
}

#[tokio::test]
async fn host_config_modifier_can_override_the_primary_network() -> anyhow::Result<()> {
    let original = network_name("modifier-original");
    let replacement = network_name("modifier-replacement");
    let docker = docker_client_instance().await?;
    // The low-level modifier does not manage networks: its target must exist.
    let owner = sleeper().with_network(&replacement).start().await?;
    let replacement_for_modifier = replacement.clone();
    let overridden = sleeper()
        .with_network((&original, ["original-alias"]))
        .with_host_config_modifier(move |host| {
            host.network_mode = Some(replacement_for_modifier.clone());
        })
        .start()
        .await?;
    let inspected = docker
        .inspect_container(
            overridden.id(),
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await?;
    let endpoints = inspected.network_settings.unwrap().networks.unwrap();
    assert!(endpoints.contains_key(&replacement));
    assert!(!endpoints.contains_key(&original));
    overridden.rm().await?;

    let unchanged = sleeper()
        .with_network((&original, ["retained-alias"]))
        .with_host_config_modifier(|host| host.memory = Some(64 * 1024 * 1024))
        .start()
        .await?;
    let inspected = docker
        .inspect_container(
            unchanged.id(),
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await?;
    assert!(
        inspected.network_settings.unwrap().networks.unwrap()[&original]
            .aliases
            .as_ref()
            .unwrap()
            .iter()
            .any(|alias| alias == "retained-alias")
    );
    unchanged.rm().await?;
    owner.rm().await?;
    Ok(())
}

#[tokio::test]
async fn selecting_a_secondary_attachment_preserves_its_aliases() -> anyhow::Result<()> {
    let a = network_name("override-a");
    let b = network_name("override-b");
    let c = network_name("override-c");
    let selected = b.clone();
    let container = sleeper()
        .with_network((&a, ["database"]))
        .add_network((&b, ["metrics"]))
        .add_network((&c, ["logs"]))
        .with_host_config_modifier(move |host| host.network_mode = Some(selected.clone()))
        .start()
        .await?;
    let docker = docker_client_instance().await?;
    let inspected = docker
        .inspect_container(
            container.id(),
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await?;
    let endpoints = inspected.network_settings.unwrap().networks.unwrap();
    let aliases = endpoints[&b].aliases.as_ref().unwrap();
    assert!(aliases.iter().any(|alias| alias == "metrics"));
    assert!(!aliases.iter().any(|alias| alias == "database"));
    assert!(!endpoints.contains_key(&a));
    assert!(endpoints[&c]
        .aliases
        .as_ref()
        .unwrap()
        .iter()
        .any(|alias| alias == "logs"));
    container.rm().await?;
    Ok(())
}
