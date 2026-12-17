# Networking

Testcontainers for Rust includes helpers for communication between containers and with the host. This page covers three workflows:

- connecting containers to networks with per-network aliases;
- mapping container ports to the host so your test code can reach services inside the container;
- exposing host ports inside a container so the container can call back into services running on your machine.

## Connecting containers with network aliases

An alias is a name for one container on one network. It is independent of the
container's global name and hostname. Different test networks can use the same
aliases without sharing the same Docker container names.

Configure attachments with a network name, a `(name, aliases)` tuple, or a
`NetworkAttachment` value:

```rust
use testcontainers::{GenericImage, ImageExt, NetworkAttachment};

let request = GenericImage::new("postgres", "17-alpine")
    .with_network(("backend", ["database", "postgres"]))
    .add_network(NetworkAttachment::new("monitoring").with_alias("database-metrics"));
assert_eq!(request.networks().len(), 2);
```

| Method | Effect |
| --- | --- |
| `with_network(attachment)` | Replaces the complete list with this attachment |
| `with_networks(attachments)` | Replaces the complete list; duplicate names merge their aliases |
| `add_network(attachment)` | Adds a network or extends the aliases of an existing attachment |

Aliases are deduplicated by their exact string value. Adding a plain network name
does not clear aliases already configured for it. Different containers have their
own attachment configurations even when they use the same network name. Cloning
an attachment intentionally copies its aliases; sharing a name does not.

To replace the list, including aliases:

```rust
use testcontainers::{GenericImage, ImageExt, NetworkAttachment};

let request = GenericImage::new("alpine", "3")
    .with_network(("old-network", ["old-alias"]))
    .with_networks([("backend", ["api"]), ("monitoring", ["metrics"])]);
assert_eq!(request.networks()[0].name(), "backend");
let default_networking = request.with_networks(Vec::<NetworkAttachment>::new());
assert!(default_networking.networks().is_empty());
```

An empty list uses Docker default networking; it does not disable networking.
Legacy modes `default`, `bridge`, `host`, `none`, and `container:<name-or-id>`
remain available through `with_network`. They must be used alone and without
aliases. `none` disables networking. Invalid combinations fail before Docker
startup. `with_hostname` does not implicitly add network aliases. Alias support
for other network drivers is ultimately determined by Docker.

If `with_host_config_modifier` overrides the primary `network_mode`, Docker uses
that mode instead. Aliases from the replaced attachment are not transferred to
it. If the mode selects another configured attachment, that attachment's aliases
are used and it is not connected a second time. Other additional attachments
remain connected. A named network selected outside the attachment list must
already exist. A missing target fails startup before container creation.

### Creation and cleanup

Building a request does not contact Docker. At startup, named networks are created
if absent. Networks already created outside this library remain externally owned
and are never removed by these attachments. Each container retains guards for
all library-managed networks until it is dropped or removed. Shared networks
remain while another managed container is using them.

The primary attachment is configured at container creation; additional networks
are connected before the container starts or readiness checks run. This also
works with Docker versions that accept only one endpoint in the create request.
Failures during connection, copying, Docker startup, readiness, or initial startup
hooks trigger a removal attempt for the created container. If Docker refuses
removal, cleanup still releases prepared leases for unused networks. Networks
selected by the primary mode or an attempted connection stay protected.
This includes reusable containers whose
initial setup fails or is cancelled; only successfully initialized containers are
kept for reuse. For ordinary containers, managed network guards are released when
their handles are dropped or removed. Successfully initialized reusable containers
retain their guards independently of handles, including while stopped. Explicit
`rm()` releases that container's retained guards; a shared network remains until
its last owner releases it. With `watchdog`, interrupt cleanup also releases the
guards of removed containers, while preserving dependencies of initialized
`Always` containers. Independent parallel starts share an existing managed network;
no single container is designated as the network's owner. Networks created in an
earlier process remain externally owned and are not removed automatically.

`TESTCONTAINERS_COMMAND=keep` disables automatic cleanup. Explicit `rm()` still
removes the container, but leaves networks preserved by `keep`. Network deletion
is best effort; a failed attempt does not block subsequent starts using the surviving network, which is then treated as externally owned. Neither
named volumes supplied by the user nor bind mounts become library-owned.
A start using a managed network whose deletion is in progress waits for that
attempt to finish. Unrelated networks proceed independently.

A primary attachment overridden by `with_host_config_modifier` is not created or
retained by the application. If the replacement network is already managed by
this library, the application shares its ownership; an external replacement stays
externally owned. Modifier-selected networks are inspected to resolve their
actual Docker identity before sharing managed ownership. This requires network
inspection permission even for externally owned networks. A sidecar retains its
own network attachments independently.

For `host-port-exposure`, the SSH sidecar uses the first configured network; the
application can have additional attachments. The existing restrictions on host
and container-sharing modes still apply.

### Reusable containers

The reuse fingerprint includes all requested networks and aliases. Before
restarting or returning a matched container, the library also checks that it is on
every effective named attachment and has its explicitly requested aliases. An
attachment replaced by a host-config modifier is not required; an additional
primary network chosen by that modifier is checked by name or Docker network ID.
Ownership lookup also inspects effective networks, including externally owned
ones, so reuse requires permission to inspect them.
Extra networks and aliases are allowed. Attachment or alias mismatches produce
`ClientError::NetworkReuse`; the library neither reconnects nor replaces the
existing container. Remove it or choose a different reuse identity to change
these settings. No network resources are created for a rejected reuse request.
See [reusable containers](reusable_containers.md) for the complete matching and
startup behavior.

See the [release migration guide](../migration/0.28-to-0.29.md#network-attachments)
for signature changes and generic wrappers.

## Exposing Container Ports to the Host

Calling `with_exposed_port` on an image request asks the container runtime to publish that container port on a random free port on the host (similar to `docker run -p`). This is the most common way to make a containerised service available to your tests.

```rust
use testcontainers::{
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};

#[tokio::test]
async fn talks_to_web_service() -> Result<(), Box<dyn std::error::Error>> {
    let container = GenericImage::new("ghcr.io/testcontainers/examples", "web")
        .with_exposed_port(8080.tcp())
        .with_wait_for(WaitFor::message_on_stdout("listening on 0.0.0.0:8080"))
        .start()
        .await?;

    let endpoint = container.get_endpoint(8080.tcp()).await?;

    let body = reqwest::get(format!("http://{endpoint}/health"))
        .await?
        .text()
        .await?;
    assert_eq!(body, "OK");

    Ok(())
}
```

The mapped host port is assigned dynamically. `get_endpoint` resolves the configured
host and returns a concrete `SocketAddr` with a mapped port of the same address
family. It prefers IPv4 when an IPv4 address and publication exist, otherwise
uses IPv6. Formatting a `SocketAddr` also adds the brackets required for IPv6 URLs.
The method does not test connectivity or wait for application readiness.

This avoids passing `localhost` together with an IPv4 port to a client that might
resolve it to `::1`. It uses the configured remote Docker host or
`TESTCONTAINERS_HOST_OVERRIDE`; it does not assume the host is local. The result
is intended for the test process, not clients in another container or network.

`get_host` and `get_host_port_ipv4` / `get_host_port_ipv6` remain available with
unchanged behavior. The latter methods select a port mapping, but do not control
how a client resolves a hostname. Keep the hostname when needed for TLS
certificate verification or SNI; using the numeric endpoint in an HTTPS URL may
require different certificates or explicit client configuration.

For full control, `container.ports().await?.bindings(port)` exposes all parsed
IP bindings in Docker inspect order. These addresses belong to the Docker host;
unspecified addresses such as `0.0.0.0` and `::` mean all interfaces, not a remote
connection destination. When several bindings match, `get_endpoint` prefers an
exact address match, then a wildcard binding, then the first binding of the same
family. Hostnames are resolved again on each call; keep the returned endpoint
when multiple clients need to share one address.

Images that need an advertised address can override `Image::exec_after_start_async`
and await `ContainerState::endpoint(port)`. The new hook delegates to the existing
synchronous `exec_after_start` by default; existing image implementations need no
changes. DNS resolution runs only when an endpoint is requested.
`ContainerState::host()` still returns the original hostname.

If you must pin a specific host port, switch to
`with_mapped_port(host_port, container_port)` instead of `with_exposed_port`.

## Exposing Host Ports to a Container

Some integration tests require containers to reach services running directly on the host. Enabling the optional `host-port-exposure` feature spins up a lightweight SSH sidecar and creates a reverse tunnel for each host port you request.

### Enable the Feature

Declare the feature flag when adding the dependency:

```sh
cargo add testcontainers --features host-port-exposure
```

It can be combined with other common crate features. Host port exposure does not support `reusable-containers`, preventing tunnels from leaking across test sessions.

### Request Host Port Access

Use `with_exposed_host_port` or `with_exposed_host_ports` to request access to host ports that are already open. Testcontainers automatically injects the `host.testcontainers.internal` alias into the container and points it at the tunnel.

```rust
use std::io::Write;
use std::net::TcpListener;
use std::thread;

use testcontainers::{
    core::{ExecCommand, IntoContainerPort},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};

const HOST_ALIAS: &str = "host.testcontainers.internal";

#[tokio::test]
async fn container_reaches_host_service() -> Result<(), Box<dyn std::error::Error>> {
    // Start a temporary HTTP server on the host.
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let host_port = listener.local_addr()?.port();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\nhello-from-host",
            );
        }
    });

    let container = GenericImage::new("alpine", "3.19")
        .with_entrypoint("/bin/sh")
        .with_cmd(["-c", "sleep 30"])
        .with_exposed_host_port(host_port)
        .start()
        .await?;

    // Verify that the container can reach the host.
    let mut exec = container
        .exec(ExecCommand::new(vec![
            "wget".into(),
            "-qO-".into(),
            format!("http://{HOST_ALIAS}:{host_port}"),
        ]))
        .await?;
    let output = String::from_utf8(exec.stdout_to_vec().await?)?;
    assert_eq!(output, "hello-from-host");

    Ok(())
}
```

All requested ports share the `host.testcontainers.internal` alias. Call `with_exposed_host_ports([port_a, port_b])` to expose multiple services at once; each container keeps its tunnels scoped to itself.

### Usage Notes

- Requested ports must be greater than zero and cannot include `22`, which is reserved for the SSH sidecar.
- Do not predefine the `host.testcontainers.internal` host entry; the feature manages it automatically.
- Host port exposure does not support Docker's `host` network mode or `container:<id>` network sharing.
- Reusable containers are rejected to avoid tunnel conflicts between test runs.

With these tools you can validate both inbound and outbound network flows without leaving the comfort of your Rust test suite.
