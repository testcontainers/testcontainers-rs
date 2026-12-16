//! Private adapters for unit tests; the HTTP fixture is shared with integration tests.
use std::{future::Future, sync::Arc};

#[path = "../tests/support/docker_api.rs"]
mod docker_api;
pub(crate) use docker_api::{Request, Response};

use crate::core::{client::Client, env::Config};

pub(crate) struct TestDocker {
    pub(crate) client: Arc<Client>,
    _server: docker_api::DockerApiServer,
}

impl TestDocker {
    pub(crate) async fn new<H, F>(handler: H) -> Self
    where
        H: Fn(Request) -> F + Send + Sync + 'static,
        F: Future<Output = Response> + Send + 'static,
    {
        let server = docker_api::DockerApiServer::new(handler).await;
        let client = Arc::new(
            Client::new_with_config(Config::for_test(server.endpoint.clone()))
                .await
                .expect("test Docker client connects"),
        );
        Self {
            client,
            _server: server,
        }
    }
}
