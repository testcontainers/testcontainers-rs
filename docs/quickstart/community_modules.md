_Testcontainers for Rust_ are provided as two separate crates: `testcontainers` and `testcontainers-modules`.

While `testcontainers` is the core crate that provides an API for working with containers in a test environment,
`testcontainers-modules` is a community-maintained crate that provides ready-to-use images (aka modules).

Usually, it's easier to depend on ready-to-use images, as it saves time and effort.
This guide will show you how to use it.

## 1. Usage

1. Depend on [testcontainers-modules] with necessary features (e.g `postgres`, `minio` etc.)
    - Enable `blocking` feature if you want to use modules
      within synchronous tests (feature-gate for `SyncRunner`)
2. Then start using the modules inside your tests with either `AsyncRunner` or `SyncRunner`

Simple example of using `postgres` module with `SyncRunner` (`blocking` and `postgres` features enabled):

```rust
use testcontainers_modules::{postgres, testcontainers::runners::SyncRunner};

#[test]
fn test_with_postgres() {
    let container = postgres::Postgres::default().start().unwrap();
    let endpoint = container.get_endpoint(5432).unwrap();
    let connection_string = &format!(
        "postgres://postgres:postgres@{endpoint}/postgres",
    );
}
```

The `get_endpoint` method requires core testcontainers 0.29.2 or later.

> You don't need to explicitly depend on `testcontainers` as it's re-exported dependency
> of `testcontainers-modules` with aligned version between these crates.
> For example:
>
>```rust
>use testcontainers_modules::testcontainers::ImageExt;
>```

You can also see [examples](https://github.com/testcontainers/testcontainers-rs-modules-community/tree/main/examples)
for more details.

## 2. How to override module defaults

Sometimes it's necessary to override default settings of the module (e.g `tag`, `name`, environment variables etc.)
In order to do that, just use extension trait [ImageExt](https://docs.rs/testcontainers/latest/testcontainers/core/trait.ImageExt.html)
that returns a customized [ContainerRequest](https://docs.rs/testcontainers/latest/testcontainers/core/struct.ContainerRequest.html):

```rust
use testcontainers_modules::{
    redis::Redis,
    testcontainers::{ContainerRequest, ImageExt},
};


/// Create a Redis module with `6.2-alpine` tag and custom password
fn create_redis() -> ContainerRequest<Redis> {
    Redis::default()
        .with_tag("6.2-alpine")
        .with_env_var("REDIS_PASSWORD", "my_secret_password")
}
```


The three selection methods replace the whole selection: `with_tag("7.4")`
clears a previous digest, `with_digest("sha256:...")` removes the tag, and
`with_tag_and_digest("7.4", "sha256:...")` explicitly supplies both.
`with_name` changes the repository without clearing the selection. Existing
`with_tag("7.4@sha256:...")` inputs continue to work.

After a common option returns a request, use `configure_image` to change module
settings while retaining the request options. For example, with a compatible
modules release and the `postgres` feature enabled:

```rust
use testcontainers_modules::{postgres::Postgres, testcontainers::ImageExt};

let request = Postgres::default()
    .with_tag("17-alpine")
    .configure_image(|postgres| postgres.with_db_name("integration_tests"));
```

Use the `testcontainers` re-export from a modules version that includes these
APIs. See the [migration guide](../migration/0.28-to-0.29.md) for accessor
changes and guidance for module authors.
