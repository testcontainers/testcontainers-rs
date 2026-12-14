use std::{
    io,
    net::{IpAddr, SocketAddr},
};

use url::Host;

use crate::{
    core::{ports::Ports, ContainerPort},
    TestcontainersError,
};

/// Errors obtaining a concrete address for a published container port.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EndpointError {
    /// Failed to obtain the host or port mappings from Docker.
    #[error(transparent)]
    Inspect(#[from] TestcontainersError),
    /// The container port has no published IP bindings.
    #[error("container port {port} has no published IP bindings")]
    PortNotPublished { port: ContainerPort },
    /// The configured host could not be resolved.
    #[error("failed to resolve container host '{host}': {source}")]
    ResolveHost {
        host: Host,
        #[source]
        source: io::Error,
    },
    /// No resolved host address has a published port of the same family.
    #[error("host '{host}' has no address matching the published bindings for {port}")]
    NoMatchingBinding { host: Host, port: ContainerPort },
}

pub(crate) async fn resolve_host(host: &Host) -> io::Result<Vec<IpAddr>> {
    match host {
        Host::Ipv4(ip) => Ok(vec![IpAddr::V4(*ip)]),
        Host::Ipv6(ip) => Ok(vec![IpAddr::V6(*ip)]),
        Host::Domain(name) => {
            // DNS returns a bounded set of addresses. Preserve their order within each family.
            let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?;
            Ok(addresses.map(|address| address.ip()).collect())
        }
    }
}

impl Ports {
    pub(crate) async fn endpoint_for(
        &self,
        host: &Host,
        port: ContainerPort,
    ) -> Result<SocketAddr, EndpointError> {
        if self.bindings(port).is_empty() {
            return Err(EndpointError::PortNotPublished { port });
        }
        let addresses = resolve_host(host)
            .await
            .map_err(|source| EndpointError::ResolveHost {
                host: host.clone(),
                source,
            })?;
        self.endpoint_for_addresses(host, port, &addresses)
    }

    pub(crate) fn endpoint_for_addresses(
        &self,
        host: &Host,
        port: ContainerPort,
        addresses: &[IpAddr],
    ) -> Result<SocketAddr, EndpointError> {
        let bindings = self.bindings(port);
        if bindings.is_empty() {
            return Err(EndpointError::PortNotPublished { port });
        }
        // Prefer IPv4 for compatibility with runtimes that only forward IPv4 ports.
        // A literal IPv6 host only produces IPv6 candidates, so it is never rewritten.
        for ipv4 in [true, false] {
            let mut candidates = addresses
                .iter()
                .copied()
                .filter(|address| address.is_ipv4() == ipv4);
            // Consider every exact candidate before falling back to another interface.
            for address in candidates.clone() {
                if let Some(binding) = bindings.iter().find(|binding| binding.ip() == address) {
                    return Ok(SocketAddr::new(address, binding.port()));
                }
            }
            if let Some(address) = candidates.next() {
                let same_family = |binding: &&SocketAddr| binding.is_ipv4() == ipv4;
                let binding = bindings
                    .iter()
                    .filter(same_family)
                    .find(|binding| binding.ip().is_unspecified())
                    // The reachable host may differ from the Docker interface due to NAT.
                    .or_else(|| bindings.iter().find(same_family));
                if let Some(binding) = binding {
                    return Ok(SocketAddr::new(address, binding.port()));
                }
            }
        }
        Err(EndpointError::NoMatchingBinding {
            host: host.clone(),
            port,
        })
    }
}

#[cfg(test)]
mod tests {
    use bollard::models::{PortBinding, PortMap};

    use super::*;

    fn mappings(bindings: &[&str]) -> Ports {
        let bindings = bindings
            .iter()
            .map(|binding| {
                let address: SocketAddr = binding.parse().unwrap();
                PortBinding {
                    host_ip: Some(address.ip().to_string()),
                    host_port: Some(address.port().to_string()),
                }
            })
            .collect();
        Ports::try_from(PortMap::from([("8080/tcp".into(), Some(bindings))])).unwrap()
    }

    fn select(bindings: &[&str], addresses: &[&str]) -> Result<SocketAddr, EndpointError> {
        mappings(bindings).endpoint_for_addresses(
            &Host::Domain("docker.example".into()),
            8080.into(),
            &addresses
                .iter()
                .map(|address| address.parse().unwrap())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn podman_empty_host_ip_supports_endpoints_without_inventing_ipv6_bindings() {
        let ports = Ports::try_from(PortMap::from([(
            "8080/tcp".into(),
            Some(vec![PortBinding {
                host_ip: Some(String::new()),
                host_port: Some("32000".into()),
            }]),
        )]))
        .unwrap();
        let host = Host::Domain("localhost".into());
        assert_eq!(
            ports
                .endpoint_for_addresses(
                    &host,
                    8080.into(),
                    &["::1".parse().unwrap(), "127.0.0.1".parse().unwrap()]
                )
                .unwrap(),
            "127.0.0.1:32000".parse::<SocketAddr>().unwrap()
        );
        assert!(matches!(
            ports.endpoint_for_addresses(&host, 8080.into(), &["::1".parse().unwrap()]),
            Err(EndpointError::NoMatchingBinding { .. })
        ));
    }

    #[test]
    fn ipv4_only_mapping_ignores_ipv6_dns_preference() {
        assert_eq!(
            select(&["0.0.0.0:32000"], &["::1", "127.0.0.1"]).unwrap(),
            "127.0.0.1:32000".parse().unwrap()
        );
    }

    #[test]
    fn dual_stack_uses_port_for_selected_family() {
        assert_eq!(
            select(&["[::]:32001", "0.0.0.0:32000"], &["::1", "127.0.0.1"]).unwrap(),
            "127.0.0.1:32000".parse().unwrap()
        );
        assert_eq!(
            select(&["0.0.0.0:32000", "[::]:32001"], &["::1"]).unwrap(),
            "[::1]:32001".parse().unwrap()
        );
    }

    #[test]
    fn ipv6_only_mapping_works_with_dual_stack_host() {
        assert_eq!(
            select(&["[::]:32001"], &["127.0.0.1", "::1"]).unwrap(),
            "[::1]:32001".parse().unwrap()
        );
    }

    #[test]
    fn remote_host_is_not_replaced_with_loopback() {
        assert_eq!(
            select(&["0.0.0.0:32000"], &["192.0.2.10"]).unwrap(),
            "192.0.2.10:32000".parse().unwrap()
        );
    }

    #[test]
    fn matching_interface_takes_priority_over_wildcard() {
        assert_eq!(
            select(&["0.0.0.0:32000", "192.0.2.10:32001"], &["192.0.2.10"]).unwrap(),
            "192.0.2.10:32001".parse().unwrap()
        );
    }

    #[test]
    fn later_exact_dns_candidate_wins_over_an_unrelated_binding() {
        assert_eq!(
            select(&["192.0.2.11:32001"], &["192.0.2.10", "192.0.2.11"]).unwrap(),
            "192.0.2.11:32001".parse().unwrap()
        );
        assert_eq!(
            select(
                &["0.0.0.0:32000", "192.0.2.11:32001"],
                &["192.0.2.10", "192.0.2.11"]
            )
            .unwrap(),
            "192.0.2.11:32001".parse().unwrap()
        );
    }

    #[test]
    fn multiple_bindings_are_preserved_and_legacy_selection_is_unchanged() {
        let ports = mappings(&["127.0.0.1:32000", "192.0.2.10:32001", "[::]:32002"]);
        assert_eq!(ports.bindings(8080).len(), 3);
        assert_eq!(ports.map_to_host_port_ipv4(8080), Some(32001));
        assert_eq!(ports.map_to_host_port_ipv6(8080), Some(32002));
        assert!(ports.bindings(9999).is_empty());
    }

    #[test]
    fn missing_port_and_incompatible_family_are_distinct() {
        assert!(matches!(
            select(&[], &["127.0.0.1"]),
            Err(EndpointError::PortNotPublished { .. })
        ));
        assert!(matches!(
            select(&["0.0.0.0:32000"], &["::1"]),
            Err(EndpointError::NoMatchingBinding { .. })
        ));
    }

    #[tokio::test]
    async fn literal_ipv6_override_never_falls_back_to_ipv4() {
        let host = Host::Ipv6("2001:db8::10".parse().unwrap());
        let ports = mappings(&["0.0.0.0:32000"]);
        assert!(matches!(
            ports.endpoint_for(&host, 8080.into()).await,
            Err(EndpointError::NoMatchingBinding { .. })
        ));
        let ports = mappings(&["0.0.0.0:32000", "[::]:32001"]);
        assert_eq!(
            ports.endpoint_for(&host, 8080.into()).await.unwrap(),
            "[2001:db8::10]:32001".parse().unwrap()
        );
    }

    #[tokio::test]
    async fn resolves_localhost_without_leaking_hostname_into_endpoint() {
        let address = mappings(&["0.0.0.0:32000"])
            .endpoint_for(&Host::Domain("localhost".into()), 8080.into())
            .await
            .unwrap();
        assert_eq!(address, "127.0.0.1:32000".parse().unwrap());
    }
}
