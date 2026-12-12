use bollard::models::PortBinding;
use testcontainers::{
    core::{ContainerState, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn ipv4_only_publication_produces_a_connectable_endpoint() -> anyhow::Result<()> {
    let node = GenericImage::new("busybox", "1.37.0")
        .with_exposed_port(8080.into())
        .with_wait_for(WaitFor::message_on_stdout("ready"))
        .with_cmd(["sh", "-c", "mkdir -p /www; echo endpoint-ok > /www/index.html; httpd -p 8080 -h /www && echo ready; sleep 300"])
        .with_host_config_modifier(|config| {
            config.port_bindings = Some(std::collections::HashMap::from([(
                "8080/tcp".into(), Some(vec![PortBinding {
                    host_ip: Some("0.0.0.0".into()), host_port: Some("0".into()),
                }]),
            )]));
        })
        .start().await?;

    let endpoint = node.get_endpoint(8080).await?;
    assert!(endpoint.is_ipv4());
    assert_eq!(endpoint.port(), node.get_host_port_ipv4(8080).await?);
    assert!(node.get_host_port_ipv6(8080).await.is_err());
    let state = ContainerState::from_container(&node).await?;
    assert_eq!(state.endpoint(8080).await?, endpoint);
    assert_eq!(state.ports().bindings(8080).len(), 1);

    let mut stream = tokio::net::TcpStream::connect(endpoint).await?;
    stream
        .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    assert!(response.contains("endpoint-ok"));
    Ok(())
}
