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

fn keep_resources() -> bool {
    std::env::var("TESTCONTAINERS_COMMAND").is_ok_and(|value| value == "keep")
}

/// Assert policy first, then explicitly remove resources preserved by Keep.
async fn assert_network_cleanup(docker: &bollard::Docker, name: &str) -> anyhow::Result<()> {
    let remaining = docker.inspect_network(name, None).await;
    if keep_resources() {
        docker.remove_network(name).await?;
        assert!(remaining.is_ok(), "Keep must preserve network {name}");
    } else {
        assert!(
            matches!(
                remaining,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                })
            ),
            "Remove must delete network {name}: {remaining:?}"
        );
    }
    Ok(())
}

async fn assert_failed_container_cleanup(
    docker: &bollard::Docker,
    name: &str,
) -> anyhow::Result<()> {
    let remaining = docker.inspect_container(name, None).await;
    if keep_resources() {
        docker
            .remove_container(
                name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await?;
        assert!(remaining.is_ok(), "Keep must preserve the failed container");
    } else {
        assert!(matches!(
            remaining,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        ));
    }
    Ok(())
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
    assert_network_cleanup(&docker, &a).await?;
    assert_network_cleanup(&docker, &b).await?;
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
    let container_name = network_name("failed-container");
    let result = GenericImage::new("alpine", "3")
        .with_entrypoint("/does-not-exist")
        .with_container_name(&container_name)
        .with_networks([&a, &b])
        .start()
        .await;
    assert!(result.is_err());
    let docker = docker_client_instance().await?;
    assert_failed_container_cleanup(&docker, &container_name).await?;
    for name in [&a, &b] {
        assert_network_cleanup(&docker, name).await?;
    }
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn named_reuse_rejects_network_configuration_changes_without_rewiring() -> anyhow::Result<()>
{
    use testcontainers::{core::ReuseError, ReuseDirective};
    let a = network_name("reuse-a");
    let b = network_name("reuse-b");
    let missing_network = network_name("reuse-nonexistent");
    let label = network_name("reuse-label");
    let name = network_name("reuse-container");
    let original = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["metrics", "extra"]))
        .with_container_name(&name)
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await?;
    let reused = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["extra", "metrics"]))
        .with_container_name(&name)
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await?;
    let same_id = original.id() == reused.id();
    let failed = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["missing"]))
        .with_container_name(&name)
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await;
    let failed_network = sleeper()
        .with_network((&a, ["db"]))
        .add_network(&missing_network)
        .with_container_name(&name)
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await;
    let alias_rejected = matches!(
        &failed,
        Err(TestcontainersError::Reuse(ReuseError::Conflict { name: occupied })) if occupied == &name
    );
    let network_rejected = matches!(
        &failed_network,
        Err(TestcontainersError::Reuse(ReuseError::Conflict { name: occupied })) if occupied == &name
    );
    let docker = docker_client_instance().await?;
    let inspected = docker.inspect_container(original.id(), None).await?;
    let unused_network = docker
        .inspect_network(
            &missing_network,
            None::<bollard::query_parameters::InspectNetworkOptions>,
        )
        .await;
    let mut containers = vec![original, reused];
    if let Ok(container) = failed {
        containers.push(container);
    }
    if let Ok(container) = failed_network {
        containers.push(container);
    }
    remove_reused_containers(containers).await?;

    assert!(same_id, "alias order must not change container identity");
    assert!(alias_rejected);
    assert!(network_rejected);
    assert_eq!(inspected.state.and_then(|state| state.running), Some(true));
    let endpoints = inspected.network_settings.unwrap().networks.unwrap();
    assert_eq!(endpoints.len(), 2);
    assert!(endpoints[&a]
        .aliases
        .as_ref()
        .unwrap()
        .iter()
        .any(|alias| alias == "db"));
    let aliases = endpoints[&b].aliases.as_ref().unwrap();
    assert!(aliases.iter().any(|alias| alias == "metrics"));
    assert!(aliases.iter().any(|alias| alias == "extra"));
    assert!(!aliases.iter().any(|alias| alias == "missing"));
    assert!(matches!(
        unused_network,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        })
    ));
    for network in [&a, &b] {
        assert_network_cleanup(&docker, network).await?;
    }
    Ok(())
}

#[cfg(feature = "reusable-containers")]
async fn remove_reused_containers(
    containers: Vec<ContainerAsync<GenericImage>>,
) -> anyhow::Result<()> {
    let mut removed = std::collections::HashSet::new();
    for container in containers {
        if removed.insert(container.id().to_owned()) {
            container.rm().await?;
        }
    }
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn unnamed_reuse_includes_networks_and_aliases_in_identity() -> anyhow::Result<()> {
    use testcontainers::ReuseDirective;
    let a = network_name("identity-a");
    let b = network_name("identity-b");
    let c = network_name("identity-c");
    let label = network_name("identity-label");
    let original = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["metrics", "extra"]))
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await?;
    let changed_aliases = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&b, ["metrics", "changed"]))
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await?;
    let changed_network = sleeper()
        .with_network((&a, ["db"]))
        .add_network((&c, ["metrics", "extra"]))
        .with_label("network-reuse-test", &label)
        .with_reuse(ReuseDirective::CurrentSession)
        .start()
        .await?;
    let ids: std::collections::HashSet<_> = [&original, &changed_aliases, &changed_network]
        .into_iter()
        .map(|container| container.id().to_owned())
        .collect();
    let docker = docker_client_instance().await?;
    let inspected = docker.inspect_container(original.id(), None).await?;
    remove_reused_containers(vec![original, changed_aliases, changed_network]).await?;

    assert_eq!(ids.len(), 3, "changed attachments need separate containers");
    let endpoints = inspected.network_settings.unwrap().networks.unwrap();
    assert_eq!(endpoints.len(), 2);
    assert!(endpoints[&a]
        .aliases
        .as_ref()
        .unwrap()
        .iter()
        .any(|alias| alias == "db"));
    assert!(!endpoints.contains_key(&c));
    let aliases = endpoints[&b].aliases.as_ref().unwrap();
    assert!(aliases.iter().any(|alias| alias == "metrics"));
    assert!(aliases.iter().any(|alias| alias == "extra"));
    assert!(!aliases.iter().any(|alias| alias == "changed"));
    for network in [&a, &b, &c] {
        assert_network_cleanup(&docker, network).await?;
    }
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
    assert_network_cleanup(&docker, &original).await?;
    assert_network_cleanup(&docker, &replacement).await?;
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
    assert_network_cleanup(&docker, &b).await?;
    assert_network_cleanup(&docker, &c).await?;
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn reusable_networks_survive_stopped_handle_drop_and_are_released_by_rm() -> anyhow::Result<()>
{
    use testcontainers::ReuseDirective;

    let docker = docker_client_instance().await?;
    for directive in [ReuseDirective::CurrentSession, ReuseDirective::Always] {
        let a = network_name("retained-a");
        let b = network_name("retained-b");
        let request = || sleeper().with_networks([&a, &b]).with_reuse(directive);
        let container = request().start().await?;
        let id = container.id().to_owned();
        container.stop().await?;
        drop(container);

        let preserved = docker.inspect_network(&a, None).await.is_ok()
            && docker.inspect_network(&b, None).await.is_ok();
        let restarted = request().start().await;
        let same_container = match restarted {
            Ok(container) => {
                let same = container.id() == id && container.is_running().await?;
                container.rm().await?;
                same
            }
            Err(error) => {
                docker.remove_container(&id, None).await?;
                for network in [&a, &b] {
                    let _ = docker.remove_network(network).await;
                }
                return Err(error.into());
            }
        };
        assert!(
            preserved,
            "stopped reusable containers still need their networks"
        );
        assert!(same_container);
        for network in [&a, &b] {
            assert_network_cleanup(&docker, network).await?;
        }
    }
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn shared_network_is_retained_until_the_last_reusable_container_is_removed(
) -> anyhow::Result<()> {
    use testcontainers::ReuseDirective;

    let name = network_name("mixed-lifetime");
    let ordinary = sleeper().with_network(&name).start().await?;
    let first_request = || {
        sleeper()
            .with_network(&name)
            .with_reuse(ReuseDirective::Always)
    };
    let second_request = || {
        sleeper()
            .with_network(&name)
            .with_reuse(ReuseDirective::CurrentSession)
    };
    let first = first_request().start().await?;
    let second = second_request().start().await?;
    first.stop().await?;
    second.stop().await?;
    drop(first);
    drop(second);
    ordinary.rm().await?;
    let docker = docker_client_instance().await?;
    assert!(docker.inspect_network(&name, None).await.is_ok());

    first_request().start().await?.rm().await?;
    assert!(docker.inspect_network(&name, None).await.is_ok());
    second_request().start().await?.rm().await?;
    assert_network_cleanup(&docker, &name).await?;
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn failed_reusable_start_does_not_retain_managed_networks() -> anyhow::Result<()> {
    use std::time::Duration;

    use testcontainers::{
        core::{error::WaitContainerError, WaitFor},
        ReuseDirective,
    };

    let docker = docker_client_instance().await?;
    for directive in [ReuseDirective::CurrentSession, ReuseDirective::Always] {
        let name = network_name("failed-reusable");
        let container_name = network_name("failed-reusable-container");
        let result = GenericImage::new("alpine", "3")
            .with_wait_for(WaitFor::message_on_stdout("never printed"))
            .with_cmd(["echo", "startup finished"])
            .with_network(&name)
            .with_reuse(directive)
            .with_container_name(&container_name)
            .with_startup_timeout(Duration::from_secs(120))
            .start()
            .await;
        assert!(
            matches!(
                &result,
                Err(TestcontainersError::WaitContainer(
                    WaitContainerError::WaitLog(_)
                ))
            ),
            "startup must fail on log EOF after creation: {:?}",
            result.as_ref().err()
        );
        assert_failed_container_cleanup(&docker, &container_name).await?;
        assert_network_cleanup(&docker, &name).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_parallel_containers_share_one_network_until_the_last_owner(
) -> anyhow::Result<()> {
    use futures::future::join_all;

    let name = network_name("parallel-owners");
    let docker = docker_client_instance().await?;
    let mut owners = Vec::new();
    for result in join_all((0..8).map(|_| sleeper().with_network(&name).start())).await {
        owners.push(result?);
    }
    let initial = docker.inspect_network(&name, None).await?.id;
    let remaining = owners.split_off(4);
    for result in join_all(owners.into_iter().map(|container| container.rm())).await {
        result?;
    }
    let mut owners = remaining;
    for result in join_all((0..4).map(|_| sleeper().with_network(&name).start())).await {
        owners.push(result?);
    }
    assert_eq!(
        docker.inspect_network(&name, None).await?.id,
        initial,
        "independent starts must share the original live network"
    );
    let last = owners.pop().unwrap();
    for result in join_all(owners.into_iter().map(|container| container.rm())).await {
        result?;
    }
    assert_eq!(docker.inspect_network(&name, None).await?.id, initial);
    last.rm().await?;
    assert_network_cleanup(&docker, &name).await?;
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn reusable_modifier_owns_the_effective_network_and_does_not_create_unused_primary(
) -> anyhow::Result<()> {
    use testcontainers::ReuseDirective;
    let docker = docker_client_instance().await?;
    for effective in [
        String::new(),
        "bridge".to_owned(),
        network_name("effective-primary"),
    ] {
        let managed_primary = !effective.is_empty() && effective != "bridge";
        let unused = network_name("unused-primary");
        let owner = if managed_primary {
            Some(sleeper().with_network(&effective).start().await?)
        } else {
            None
        };
        let request = || {
            let primary = effective.clone();
            sleeper()
                .with_network(&unused)
                .with_reuse(ReuseDirective::Always)
                .with_host_config_modifier(move |host| host.network_mode = Some(primary.clone()))
        };
        let container = request().start().await?;
        let id = container.id().to_owned();
        container.stop().await?;
        if let Some(owner) = owner {
            owner.rm().await?;
        }
        let unused_absent = matches!(
            docker.inspect_network(&unused, None).await,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        );
        if managed_primary {
            assert!(docker.inspect_network(&effective, None).await.is_ok());
        }
        drop(container);
        let acquired = request().start().await?;
        let same = acquired.id() == id;
        acquired.rm().await?;
        assert!(
            unused_absent,
            "the overridden primary must never be created or retained"
        );
        assert!(same);
        if managed_primary {
            assert_network_cleanup(&docker, &effective).await?;
        }
    }
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn reusable_network_selected_by_full_id() -> anyhow::Result<()> {
    use testcontainers::ReuseDirective;
    let docker = docker_client_instance().await?;
    let name = network_name("primary-id");
    let network = docker
        .create_network(bollard::models::NetworkCreateRequest {
            name,
            ..Default::default()
        })
        .await?;
    let result = async {
        for selector in [network.id.clone(), network.id[..12].to_owned()] {
            let request = || {
                let id = selector.clone();
                sleeper()
                    .with_reuse(ReuseDirective::Always)
                    .with_host_config_modifier(move |host| host.network_mode = Some(id.clone()))
            };
            let first = request().start().await?;
            let id = first.id().to_owned();
            let acquired = request().start().await;
            first.rm().await?;
            let acquired = acquired?;
            assert_eq!(acquired.id(), id);
            acquired.rm().await?;
        }
        anyhow::Ok(())
    }
    .await;
    docker.remove_network(&network.id).await?;
    result
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn externally_removed_reusable_container_releases_old_network_ownership() -> anyhow::Result<()>
{
    use testcontainers::ReuseDirective;
    let docker = docker_client_instance().await?;
    let name = network_name("removed-reusable");
    let request = || {
        sleeper()
            .with_network(&name)
            .with_reuse(ReuseDirective::Always)
    };
    let first = request().start().await?;
    let old_id = first.id().to_owned();
    drop(first);
    docker
        .remove_container(
            &old_id,
            Some(bollard::query_parameters::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await?;
    let replacement = request().start().await?;
    assert_ne!(replacement.id(), old_id);
    replacement.rm().await?;
    if std::env::var("TESTCONTAINERS_COMMAND").is_ok_and(|value| value == "keep") {
        docker.inspect_network(&name, None).await?;
        docker.remove_network(&name).await?;
    } else {
        // Historical ownership is reclaimed by an owned job independently of
        // the replacement's removal, so wait for that job's observable result.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match docker.inspect_network(&name, None).await {
                    Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => return anyhow::Ok(()),
                    Err(error) => return Err(error.into()),
                    Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                }
            }
        })
        .await??;
    }
    Ok(())
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn externally_renamed_reusable_container_keeps_its_network_ownership() -> anyhow::Result<()> {
    use testcontainers::ReuseDirective;
    let docker = docker_client_instance().await?;
    let name = network_name("renamed-reusable");
    let request = || {
        sleeper()
            .with_network(&name)
            .with_reuse(ReuseDirective::Always)
    };
    let first = request().start().await?;
    docker
        .rename_container(
            first.id(),
            bollard::query_parameters::RenameContainerOptions {
                name: network_name("renamed-container"),
            },
        )
        .await?;
    // Keep it stopped: Docker itself does not protect the attachment from network deletion.
    first.stop().await?;
    let replacement = request().start().await?;
    assert_ne!(first.id(), replacement.id());
    replacement.rm().await?;
    let retained = docker.inspect_network(&name, None).await.is_ok();
    first.rm().await?;
    if docker.inspect_network(&name, None).await.is_ok() {
        docker.remove_network(&name).await?;
    }
    assert!(
        retained,
        "a renamed but existing container still owns its network"
    );
    Ok(())
}

#[tokio::test]
async fn external_network_consumer_does_not_poison_subsequent_starts() -> anyhow::Result<()> {
    let docker = docker_client_instance().await?;
    let name = network_name("foreign-consumer");
    let owner = sleeper().with_network(&name).start().await?;
    let foreign = docker
        .create_container(
            None::<bollard::query_parameters::CreateContainerOptions>,
            bollard::models::ContainerCreateBody {
                image: Some("alpine:3".to_owned()),
                cmd: Some(vec!["sleep".to_owned(), "3600".to_owned()]),
                host_config: Some(bollard::models::HostConfig {
                    network_mode: Some(name.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
    docker.start_container(&foreign.id, None).await?;
    let removal = owner.rm().await;
    let result = sleeper().with_network(&name).start().await;
    if let Ok(container) = &result {
        assert!(container.is_running().await?);
    }
    docker
        .remove_container(
            &foreign.id,
            Some(bollard::query_parameters::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await?;
    let result = match result {
        Ok(container) => container.rm().await,
        Err(error) => Err(error),
    };
    if docker.inspect_network(&name, None).await.is_ok() {
        docker.remove_network(&name).await?;
    }
    if std::env::var("TESTCONTAINERS_COMMAND").is_ok_and(|value| value == "keep") {
        assert!(removal.is_ok());
    } else {
        assert!(
            removal.is_err(),
            "Docker rejects removal while the external consumer is attached"
        );
    }
    result?;
    Ok(())
}
