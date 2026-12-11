use testcontainers::{
    core::{ImageSelection, WaitFor},
    GenericImage, Image, ImageExt,
};

struct Pinned;
impl Image for Pinned {
    fn name(&self) -> &str {
        "example"
    }
    fn image_selection(&self) -> ImageSelection {
        ImageSelection::Digest("sha256:abc".into())
    }
    fn ready_conditions(&self) -> Vec<WaitFor> {
        vec![]
    }
}

#[test]
fn overrides_replace_selection_and_preserve_repository() {
    assert_eq!(Pinned.with_tag("2").descriptor(), "example:2");
    assert_eq!(
        Pinned.with_tag_and_digest("2", "sha256:def").descriptor(),
        "example:2@sha256:def"
    );
    assert_eq!(
        Pinned.with_name("mirror:5000/example").descriptor(),
        "mirror:5000/example@sha256:abc"
    );
    assert_eq!(
        Pinned.with_tag("2").with_digest("sha256:def").descriptor(),
        "example@sha256:def"
    );
    assert_eq!(
        Pinned.with_digest("sha256:def").with_tag("2").descriptor(),
        "example:2"
    );
}

#[test]
fn legacy_tag_strings_round_trip_without_normalization() {
    for tag in ["2", "2@sha256:abc", "@sha256:abc", "2@", "2@@sha256:abc"] {
        assert_eq!(
            GenericImage::new("registry:5000/repo", tag)
                .with_name("mirror/repo")
                .descriptor(),
            format!("mirror/repo:{tag}")
        );
        assert_eq!(Pinned.with_tag(tag).descriptor(), format!("example:{tag}"));
    }
}

#[test]
fn digest_only_generic_image_needs_no_tag() {
    let image =
        GenericImage::new_with_selection("example", ImageSelection::Digest("sha256:abc".into()));
    assert_eq!(
        image.with_name("mirror/example").descriptor(),
        "mirror/example@sha256:abc"
    );
}

#[test]
fn configure_image_preserves_request_options() {
    let request = GenericImage::new("example", "1")
        .with_digest("sha256:abc")
        .with_name("mirror/example")
        .with_network("test-net")
        .with_env_var("KEY", "value")
        .configure_image(|image| {
            image.with_exposed_port(testcontainers::core::IntoContainerPort::tcp(80))
        });
    assert_eq!(request.descriptor(), "mirror/example@sha256:abc");
    assert_eq!(request.network().as_deref(), Some("test-net"));
    assert!(request.env_vars().any(|(k, v)| k == "KEY" && v == "value"));
    assert_eq!(request.expose_ports().len(), 1);
}

#[tokio::test]
async fn docker_runs_digest_only_and_tag_annotated_digest() -> anyhow::Result<()> {
    use testcontainers::runners::AsyncRunner;
    let _ = GenericImage::new("alpine", "3").pull_image().await?;
    let docker = testcontainers::core::client::docker_client_instance().await?;
    let image = docker
        .inspect_image(
            "alpine:3",
            None::<bollard::query_parameters::InspectImageOptions>,
        )
        .await?;
    let reference = image
        .repo_digests
        .as_ref()
        .and_then(|r| r.first())
        .expect("pulled image has a digest");
    let (_, digest) = reference.split_once('@').expect("repository digest");
    for selection in [
        ImageSelection::Digest(digest.into()),
        ImageSelection::TagAndDigest {
            tag: "deliberately-not-a-real-tag".into(),
            digest: digest.into(),
        },
    ] {
        let container = GenericImage::new_with_selection("alpine", selection)
            .with_cmd(["sleep", "60"])
            .start()
            .await?;
        assert!(container.is_running().await?);
        container.rm().await?;
    }
    Ok(())
}

#[test]
fn module_selection_preserves_composite_tag_input() {
    struct Legacy;
    impl Image for Legacy {
        fn name(&self) -> &str {
            "example"
        }
        fn image_selection(&self) -> testcontainers::core::ImageSelection {
            testcontainers::core::ImageSelection::from_tag("1@sha256:abc")
        }
        fn ready_conditions(&self) -> Vec<WaitFor> {
            vec![]
        }
    }
    assert_eq!(
        Legacy.with_name("mirror:5000/example").descriptor(),
        "mirror:5000/example:1@sha256:abc"
    );
}
