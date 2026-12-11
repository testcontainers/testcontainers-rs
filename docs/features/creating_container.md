# Creating containers

Build a container request by chaining `ImageExt` methods on an image, then start it with
`AsyncRunner` or `SyncRunner`.

```rust
use testcontainers::{
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};

let _container = GenericImage::new("redis", "7.2.4")
    .with_exposed_port(6379.tcp())
    .with_env_var("DEBUG", "1")
    .configure_image(|image| {
        image.with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
    })
    .start()
    .await
    .unwrap();
```

## Common settings

- Ports and networking: use `with_exposed_port`, `with_mapped_port`, or `with_network`
  (see [networking](networking.md)).
- Files and mounts: use `with_copy_to` and `with_mount` (see [files](files.md)).
- Readiness: use `with_wait_for` or health checks (see [wait strategies](wait_strategies.md)).
- Execution hooks: use `exec_after_start` or `exec_before_ready` on images
  (see [exec commands](exec_commands.md)).

## Custom images

If you want a strongly-typed image with reusable defaults, define your own type and implement
`Image` for it, then use it like any other image (for example, `RedisImage` or `PostgresImage`).
Before rolling your own, check the community modules that already package popular services:
[`community modules`][community-modules] and the
[`testcontainers-rs-modules-community` repo][community-modules-repo].

```rust
use testcontainers::{
    core::{ContainerPort, ImageSelection, WaitFor},
    runners::AsyncRunner,
    Image,
};

#[derive(Debug, Clone)]
struct RedisImage {
    ports: [ContainerPort; 1],
}

impl Default for RedisImage {
    fn default() -> Self {
        Self {
            ports: [ContainerPort::Tcp(6379)],
        }
    }
}

impl Image for RedisImage {
    fn name(&self) -> &str {
        "redis"
    }

    fn image_selection(&self) -> ImageSelection {
        ImageSelection::Tag("7.2.4".into())
    }

    fn ready_conditions(&self) -> Vec<WaitFor> {
        vec![WaitFor::message_on_stdout("Ready to accept connections")]
    }

    fn expose_ports(&self) -> &[ContainerPort] {
        &self.ports
    }
}

let _container = RedisImage::default().start().await.unwrap();
```

## Advanced settings

If you need to tweak Docker `HostConfig` fields that are not exposed by the high-level API, use
`ImageExt::with_host_config_modifier` to apply a single callback just before container creation.
The modifier runs after `testcontainers` fills in its defaults. If you call it multiple times,
the last modifier wins.

```rust
use testcontainers::{GenericImage, ImageExt};

let image = GenericImage::new("testcontainers/helloworld", "1.3.0")
    .with_host_config_modifier(|host_config| {
        host_config.cpu_period = Some(100_000);
        host_config.cpu_quota = Some(200_000);
    });
```

[community-modules]: ../quickstart/community_modules.md
[community-modules-repo]: https://github.com/testcontainers/testcontainers-rs-modules-community

## Selecting image content

An image can be selected by tag, by digest alone, or by tag and digest together:

```rust,no_run
use testcontainers::{GenericImage, ImageExt, core::ImageSelection};

let by_tag = GenericImage::new("redis", "7.4");
let by_digest = GenericImage::new_with_selection(
    "redis",
    ImageSelection::Digest("sha256:<digest>".into()),
);
let annotated = by_tag.with_tag_and_digest("7.4", "sha256:<digest>");
```

`with_tag`, `with_digest`, and `with_tag_and_digest` replace the whole selection.
`with_name` changes only the repository, retaining the selection. When both a tag
and digest are present, the digest selects the content. A manifest-list digest
still allows Docker to select the requested platform.

Existing `tag@digest` inputs to `GenericImage::new`, `with_tag`, and
`ImageSelection::from_tag` retain their original string representation. Reference validation
remains with Docker, so malformed legacy inputs are not silently repaired.
Every module implements `Image::image_selection`; the former `Image::tag` method is
removed. Modules migrating composite tag defaults can use
`ImageSelection::from_tag` in their selection implementation.

Complete references can be parsed using `FromStr`, then converted into an image:

```rust
use testcontainers::{GenericImage, core::ImageReference};

let reference: ImageReference = "localhost:5000/team/redis:7.4".parse()?;
let image = GenericImage::from(reference);
# Ok::<(), testcontainers::core::ParseImageReferenceError>(())
```

Parsing returns `ParseImageReferenceError` for malformed syntax or digest encoding.
It preserves the image name without expanding Docker Hub defaults. A bare name
such as `redis` selects `latest` when parsed. In contrast, `ImageReference::new`
just combines already separated name and selection; Docker still validates that
path when pulling or creating a container.

## Configuring a module after request options

Common options return a `ContainerRequest<I>`. Use `configure_image` to change the
underlying module without losing the request's image overrides, environment,
network, or other options:

```rust,no_run
use testcontainers::{GenericImage, ImageExt, core::IntoContainerPort};

let request = GenericImage::new("redis", "7.4")
    .with_network("test-network")
    .with_tag("7.4-alpine")
    .configure_image(|image| image.with_exposed_port(6379.tcp()));
```

The closure transforms the same module type. Request overrides continue to take
precedence over any defaults changed by the closure.

For compatibility details and before/after examples, see the
[release migration guide](../migration/0.28-to-next.md).
