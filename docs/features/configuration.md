# Custom configuration

You can override some default properties if your environment requires that.

## Configuration locations

The configuration may be loaded from multiple locations. Properties are considered in the following order:

1. Environment variables
2. `~/.testcontainers.properties` file (a Java properties file, enabled by the `properties-config` feature)
   Example locations:  
   **Linux:** `/home/myuser/.testcontainers.properties`  
   **Windows:** `C:/Users/myuser/.testcontainers.properties`  
   **macOS:** `/Users/myuser/.testcontainers.properties`

## Docker host resolution

The host is resolved in the following order:

1. Docker host from the `tc.host` property in the `~/.testcontainers.properties` file.
2. `DOCKER_HOST` environment variable.
3. Docker host from the "docker.host" property in the `~/.testcontainers.properties` file.
4. On Unix, the first existing socket at `/var/run/docker.sock`,
   `${XDG_RUNTIME_DIR}/.docker/run/docker.sock`, `${HOME}/.docker/run/docker.sock`,
   `${HOME}/.docker/desktop/docker.sock`, or `${XDG_RUNTIME_DIR}/docker.sock`,
   in that order.
5. Else, the platform's default Docker socket will be returned.

## Container host resolution

The host used to reach a container's exposed ports (e.g. by `ContainerAsync::get_host`) is resolved in the following order:

1. `TESTCONTAINERS_HOST_OVERRIDE` environment variable.
2. The host of the Docker host URL, when it is a `tcp`, `http` or `https` URL.
3. When the Docker host is a socket and the tests run inside a container, the gateway of the `bridge` network.
4. Else, `localhost`.

`TESTCONTAINERS_HOST_OVERRIDE` changes only where containers are reached, not how the Docker daemon is reached.
Supply a hostname or IP address without a URL scheme or port. Enclose IPv6
addresses in brackets, for example `[::1]`. Blank values are ignored; other
invalid values fail configuration.
Use it when the two differ, e.g. when tests talk to a Docker-in-Docker daemon over a socket but its ports are published on another address.

## Docker authentication

Sometimes the Docker images you use live in a private Docker registry.
For that reason, Testcontainers for Rust gives you the ability to read the Docker configuration and retrieve the authentication for a given registry.
Configuration is fetched in the following order:

1. `DOCKER_AUTH_CONFIG` environment variable, unmarshalling the string value from its JSON representation and using it as the Docker config.
2. `DOCKER_CONFIG` environment variable, as an alternative path to the directory containing Docker `config.json` file.
3. else it will load the default Docker config file, which lives in the user's home, e.g. `~/.docker/config.json`.

## bollard, rustls and SSL Cryptography providers

`testcontainers` uses [`bollard`](https://docs.rs/bollard/latest/bollard/) to interact with the Docker API.

`bollard` in turn has options provided by `rustls` to configure its SSL cryptography providers.

The `testcontainers` feature flags to control this are as follows:

* `ring` - use `rustls` with `ring` as the cryptography provider (default)
* `aws-lc-rs` - use `rustls` with `aws-lc-rs` as the cryptography provider
* `ssl` - use `rustls` with a custom cryptography provider configuration - see [bollard](https://docs.rs/bollard/latest/bollard/#feature-flags) and [rustls](https://docs.rs/rustls/latest/rustls/#cryptography-providers) documentation for more.

## Podman Docker compatibility

Install `podman` + `podman-docker` packages for your system.

```sh
systemctl --user enable podman.socket
systemctl --user start podman.socket
systemctl --user status podman.socket

export DOCKER_HOST=unix:///run/user/$UID/podman/podman.sock
```

## Container cleanup

By default, non-reusable containers are removed when dropped. When `start()` fails
or times out after Docker returns the container ID, the library attempts to remove
the new container, including reusable ones. If a timeout or cancellation happens
before the ID is returned, removal cannot be attempted and Docker may still create
the container. See the [reusable container guide](reusable_containers.md).
Docker can also reject cleanup; a reusable container left with incomplete
initialization must be removed before retrying in the same process. An existing
reusable container is retained if its readiness check fails.
Set `TESTCONTAINERS_COMMAND=keep` before client initialization to
disable automatic cleanup for debugging, including after a startup failure.
An explicit `rm()` still removes the container and its anonymous volumes, even
with `keep` or reuse enabled.

The optional `watchdog` feature cleans up registered containers on process
interruptions. On Unix it handles `SIGINT`, `SIGTERM`, and `SIGQUIT`. On Windows
it handles `CTRL+C`, `CTRL+BREAK`, and console close. The first interrupt tries
to stop containers gracefully and then removes them; a second interrupt skips
waiting for graceful stops and force-removes them. A stop request is bounded to
seven seconds. Graceful cleanup has a seven-second budget; expiration or a
second interrupt starts force removal with a further two-second budget. Windows
console close goes directly to that bounded force-removal phase. Network cleanup
cannot delay process exit indefinitely, and a paused caller runtime does not
prevent watchdog from issuing its own container removal requests. Network cleanup
uses the same ownership rules; a busy network operation is skipped rather than
blocking shutdown. Successfully initialized `Always` containers are preserved;
`CurrentSession` containers remain eligible for interrupt cleanup even after their
handles are dropped. Newly created containers remain eligible during startup,
including `Always` containers, until initialization succeeds. The handler is
installed before creation, and shutdown accounts for still-admitted starts that
return their Docker IDs during the cleanup budget. `keep` disables
watchdog registration. When removing a reusable container, watchdog cleanup also
releases its library-managed networks; networks still needed by another reusable
container are preserved.

Neither the watchdog nor `CurrentSession` installs cleanup on normal process exit.
They cannot clean up after `SIGKILL`.

Once a handled interrupt starts cleanup, new starts are rejected. A new container
whose startup has not committed successfully returns an error if cleanup wins
that ordering; an already initialized `Always` container is preserved.

Cancelling an explicit `rm()` future stops waiting for its result. Its cleanup
continues on the current runtime, which must remain running until cleanup finishes.
If synchronous Drop encounters a network operation on its caller's runtime,
it defers that lease release until the runtime can run again. Explicit `rm().await`
awaits network DELETEs initiated by its own cleanup and reports their errors.
An earlier automatic deletion may finish after `rm()` returns once this
container's network ownership is already released; that task logs its errors.
Network deletion remains best effort. A failed attempt is not retried implicitly
by a later start; a surviving network can be used as an externally owned network.
Historical records for externally removed reusable containers are checked in owned
tasks on the existing runtime. They do not delay the requested start or removal,
and their network cleanup may finish later. The runtime must remain running.
A later start using the same managed network waits for its active deletion
attempt to finish; unrelated networks proceed independently.
The watchdog feature is optional; ordinary `Drop`, `rm()`, and shared-network
ownership do not depend on it.

Containers carry `org.testcontainers=true` and
`org.testcontainers.managed-by=testcontainers` labels for tooling. Reusable
containers additionally carry a versioned configuration fingerprint. Existing
containers are accepted only when their fingerprint and reuse scope match;
older containers are not adopted automatically by name or labels. See
[reusable containers](reusable_containers.md) for matching, concurrency and
migration details.
