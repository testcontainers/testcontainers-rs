# Rust and Docker requirements

Testcontainers 0.29 requires **Rust 1.89 or newer**. When upgrading from 0.28,
see the [migration guide](../migration/0.28-to-0.29.md).

## Docker runtime

Testcontainers requires a Docker-API compatible container runtime. 
During development, Testcontainers is actively tested against recent versions of Docker on Linux, as well as against Docker Desktop on Mac and Windows. 
The client negotiates the Docker API version at initialization. The daemon must
be reachable at that point; proxies and mock daemons must support `GET /version`.

These Docker environments are automatically detected and used by Testcontainers without any additional configuration being necessary.

It is possible to configure Testcontainers to work for other Docker setups, such as a remote Docker host or Docker alternatives. 
However, these are not actively tested in the main development workflow, so not all Testcontainers features might be available and additional manual configuration might be necessary.

See [custom configuration](../features/configuration.md) for more information on how to configure Testcontainers for your specific Docker setup.

If you have further questions about configuration details for your setup or whether it supports running Testcontainers-based tests, 
please contact the Testcontainers team and other users from the Testcontainers community on [Slack](https://slack.testcontainers.org/).
