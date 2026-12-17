//! A small HTTP Docker API fixture with isolated configuration for each test.
use std::{future::Future, sync::Arc};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct Response {
    status: Option<u16>,
    body: String,
}

impl Response {
    // The same fixture is compiled separately by library and integration tests.
    #[allow(dead_code)]
    pub(crate) fn disconnect() -> Self {
        Self {
            status: None,
            body: String::new(),
        }
    }

    pub(crate) fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            body: body.into(),
        }
    }
}

pub(crate) struct DockerApiServer {
    pub(crate) endpoint: String,
    listener: JoinHandle<()>,
}

impl DockerApiServer {
    pub(crate) async fn new<H, F>(handler: H) -> Self
    where
        H: Fn(Request) -> F + Send + Sync + 'static,
        F: Future<Output = Response> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test Docker binds");
        let host = format!("tcp://{}", listener.local_addr().unwrap());
        let handler = Arc::new(handler);
        let listener = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("test Docker accepts");
                let handler = handler.clone();
                tokio::spawn(async move {
                    let (request, stream) = Request::read(stream).await;
                    let response = if request.path == "/version" {
                        Response::new(200, r#"{"ApiVersion":"1.45"}"#)
                    } else {
                        handler(request).await
                    };
                    response.write(stream).await;
                });
            }
        });
        Self {
            endpoint: host,
            listener,
        }
    }
}

impl Drop for DockerApiServer {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl Request {
    async fn read(mut stream: TcpStream) -> (Self, TcpStream) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            assert!(head.len() < 16 * 1024, "test request head too large");
            head.push(stream.read_u8().await.expect("test Docker reads request"));
        }
        let head = String::from_utf8(head).unwrap();
        let mut line = head.lines().next().unwrap().split_whitespace();
        let method = line.next().unwrap().to_owned();
        let path = line.next().unwrap().to_owned();
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.trim().parse::<usize>().unwrap())
            .unwrap_or(0);
        assert!(length < 64 * 1024, "test request body too large");
        let mut body = vec![0; length];
        stream
            .read_exact(&mut body)
            .await
            .expect("test Docker reads body");
        (Self { method, path, body }, stream)
    }
}

impl Response {
    async fn write(self, mut stream: TcpStream) {
        let Some(status) = self.status else { return };
        let response = format!("HTTP/1.1 {} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            status, self.body.len(), self.body);
        // A cancelled stop request can close the peer before the fixture answers.
        let _ = stream.write_all(response.as_bytes()).await;
    }
}
