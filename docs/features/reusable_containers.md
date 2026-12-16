# Reusable containers

Reuse keeps a container after its handle is dropped so later requests can use
the same container and its data. Enable the experimental feature explicitly:

```toml
testcontainers = { version = "0.29", features = ["reusable-containers"] }
```

Then choose reuse for the request:

```rust
use testcontainers::{
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt, ReuseDirective,
};

// Inside an async function or test:
let redis = GenericImage::new("redis", "7.4.0")
    .with_exposed_port(6379.tcp())
    .with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
    .with_reuse(ReuseDirective::Always)
    .start()
    .await?;
```

An explicit container name or user label is optional. Matching requests without
a name receive a deterministic generated name.

| Directive | Matching scope | Behavior when the handle is dropped |
| --- | --- | --- |
| `Never` (default) | Starts a new container | Normal automatic cleanup |
| `CurrentSession` | The current process | Keeps the container |
| `Always` | Can reuse a container from an earlier process | Keeps the container |

`CurrentSession` restricts matching; it does not install cleanup at normal process
exit. Each test binary, and each process started by a test runner, has its own
session. An explicit `container.rm().await` still removes a reusable container.
See [container cleanup](configuration.md#container-cleanup) for other cleanup
options. With the optional `watchdog` feature, process interruptions remove
`CurrentSession` containers, including those whose handles have been dropped;
`Always` containers are preserved after successful initialization. Global `keep`
disables both kinds of automatic cleanup. If interrupt cleanup begins before a
new container finishes startup, that startup returns an error and the new resource
is eligible for cleanup. Once cleanup has begun, further starts are rejected.

Successfully initialized reusable containers also retain their library-managed
networks, including while stopped and after handles are dropped. Explicit `rm()`
releases that container's network ownership. Shared networks stay until their last
owner releases them. This retention does not install normal process-exit cleanup.
Networks already present when a new process starts remain externally owned.

## Matching configuration

Reuse compares a versioned fingerprint of the effective Docker creation
configuration. It includes the image reference, platform, command, environment,
mounts, port configuration, health check, user labels, and requested networks
and aliases. Changes made by `with_host_config_modifier` participate in this
fingerprint.

Copied contents, their destination paths and permissions are included too. The
library snapshots copied inputs before matching and uploads that same snapshot
when creating a container. These snapshots use temporary files so large inputs
do not need to fit in memory. File modification times do not affect matching.
Keep source files stable while the snapshot is captured; reading a directory is
not an atomic filesystem snapshot. Reuse does not compare the current container
filesystem with the original copied inputs or upload them again.
Bind-mounted file contents remain mutable data; reuse
identifies the mount and its options without snapshotting that data.

Startup timeouts, readiness conditions and log consumers do not change identity.
Hooks are arbitrary Rust code and cannot be fingerprinted automatically. When
changing custom initialization without changing the Docker configuration, add or
update a user label such as:

```rust
let request = GenericImage::new("redis", "7.4.0")
    .with_label("com.example.fixture-version", "2")
    .with_reuse(ReuseDirective::Always);
```

Moving a registry tag does not invalidate an existing reusable container. Select
an image digest when you need exact image contents.

With `with_container_name`, the name must identify a container with the expected
fingerprint and reuse scope. An occupied name with a different configuration, an
unverified container, or another process's `CurrentSession` container produces a
reuse conflict. The library leaves that container untouched. Choose another name
or remove the existing container yourself.

## Startup and concurrency

For a newly created container, inputs are copied and startup hooks and readiness
checks finish before `start()` returns. Reusing an already running container
checks readiness again without repeating startup hooks. Reusing a stopped
container restarts it and runs startup hooks and readiness checks for that start.
Copied inputs are only uploaded on initial creation.

Within one process, concurrent requests for the same Docker target and container
name share a lock through initialization. A second caller cannot observe a
successful handle before the first caller finishes preparation. This does not
provide atomic startup across separate processes: concurrent processes can
receive a name conflict or encounter a container that is still being prepared.

After a failed startup, removal of a newly created container is attempted unless
cleanup is disabled. Docker can reject removal and leave the container behind.
A failed readiness check while acquiring an existing reusable container does not
remove that container. If initialization or a restart fails or is cancelled and
the container remains, later acquisition in the same process fails with
`ReuseError::IncompleteStartup`. Remove that container before retrying. This
initialization tracking does not survive process exit.
If creation is cancelled before Docker returns its ID,
Docker may still create the resource; it can require manual inspection and
removal before retrying.

Reuse cannot currently be combined with host port exposure through
`with_exposed_host_port` or `with_exposed_host_ports`. That setup depends on an
additional sidecar connection whose lifetime does not match persistent reuse.

## Existing reusable containers

Older containers do not carry the configuration fingerprint used by this
matching scheme. They are not adopted automatically based on a name or labels.
If an old container occupies an explicit name, preserve any data you need,
remove that container once, and rerun the tests:

```sh
docker rm --force my-test-redis
```

The library never deletes a conflicting legacy container automatically.
Unnamed requests use generated names and may create a new container alongside
an older reusable container. Remove obsolete containers when you no longer need
them. Fingerprint schema changes can likewise require a new container.
