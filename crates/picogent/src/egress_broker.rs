//! Destination admission for daemon-mediated worker egress.
//!
//! This module decides whether one active execution may open a TCP connection
//! and pins hostname resolution to the addresses the daemon checked. It does
//! not provide the private transport, byte relay, or OS network isolation.

use neurust::permission::ToolAccessPolicy;
use neurust::tool::NetworkDestination;
use std::net::{IpAddr, SocketAddr};

/// A destination admitted by the active execution's immutable tool policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedDestination {
    pub requested_host: String,
    pub port: u16,
    pub addresses: Vec<SocketAddr>,
}

/// Check the exact tool/host/port grant, resolve on the daemon, and reject
/// hostname answers that target private, loopback, or link-local networks.
///
/// A literal IP grant is explicit authorization for that IP, including a
/// private address. The caller must connect only to one of the returned socket
/// addresses; it must not resolve `requested_host` again in the worker.
pub async fn admit(
    policy: &ToolAccessPolicy,
    tool: &str,
    destination: &NetworkDestination,
) -> Result<AdmittedDestination, String> {
    validate_destination(destination)?;
    let literal_ip = parse_ip_host(&destination.host);
    let grant_matches = policy.egress.iter().any(|grant| {
        grant.tool == tool
            && grant.ports.contains(&destination.port)
            && match (literal_ip, parse_ip_host(&grant.host)) {
                (Some(requested), Some(granted)) => requested == granted,
                (None, None) => normalize_host(&grant.host) == normalize_host(&destination.host),
                _ => false,
            }
    });
    if !grant_matches {
        return Err("destination is not granted to this tool".to_owned());
    }

    let addresses = if let Some(ip) = literal_ip {
        vec![SocketAddr::new(ip, destination.port)]
    } else {
        let resolved = tokio::net::lookup_host((destination.host.as_str(), destination.port))
            .await
            .map_err(|_| "daemon could not resolve the granted destination".to_owned())?;
        let mut addresses = resolved.collect::<Vec<_>>();
        addresses.sort_unstable();
        addresses.dedup();
        validate_hostname_addresses(&addresses)?;
        addresses
    };
    if addresses.is_empty() {
        return Err("destination resolved to no addresses".to_owned());
    }

    Ok(AdmittedDestination {
        requested_host: destination.host.clone(),
        port: destination.port,
        addresses,
    })
}

fn validate_destination(destination: &NetworkDestination) -> Result<(), String> {
    let host = destination.host.as_str();
    if host.is_empty()
        || host.len() > 253
        || destination.port == 0
        || host.chars().any(char::is_control)
        || host.chars().any(char::is_whitespace)
        || host.contains(['/', '\\', '@', '#', '?'])
        || (host.contains(':') && parse_ip_host(host).is_none())
    {
        return Err("destination must be a host name or IP address and nonzero port".to_owned());
    }
    Ok(())
}

fn parse_ip_host(host: &str) -> Option<IpAddr> {
    let unwrapped = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host);
    unwrapped.parse().ok()
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn validate_hostname_addresses(addresses: &[SocketAddr]) -> Result<(), String> {
    if addresses.is_empty() {
        return Err("destination resolved to no addresses".to_owned());
    }
    if addresses.iter().any(|address| !is_allowed_hostname_address(address.ip())) {
        return Err("hostname resolves to a private, loopback, or link-local address".to_owned());
    }
    Ok(())
}

fn is_allowed_hostname_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_broadcast()
        }
        IpAddr::V6(ip) => {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_unique_local()
                && !ip.is_unicast_link_local()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neurust::permission::EgressGrant;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn policy(host: &str) -> ToolAccessPolicy {
        ToolAccessPolicy {
            tools: Vec::new(),
            egress: vec![EgressGrant {
                tool: "webfetch".to_owned(),
                host: host.to_owned(),
                ports: vec![443],
            }],
        }
    }

    #[test]
    fn hostname_resolution_rejects_private_or_mixed_answers() {
        let public = SocketAddr::from(([1, 1, 1, 1], 443));
        let private = SocketAddr::from(([127, 0, 0, 1], 443));
        assert!(validate_hostname_addresses(&[public]).is_ok());
        assert!(validate_hostname_addresses(&[public, private]).is_err());
        assert!(validate_hostname_addresses(&[]).is_err());
    }

    #[test]
    fn hostname_resolution_rejects_ipv6_local_addresses() {
        let local = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443);
        assert!(validate_hostname_addresses(&[local]).is_err());
        let unique_local = SocketAddr::new("fc00::1".parse().unwrap(), 443);
        assert!(validate_hostname_addresses(&[unique_local]).is_err());
    }

    #[tokio::test]
    async fn literal_private_ip_requires_and_accepts_an_exact_ip_grant() {
        let destination = NetworkDestination { host: "192.168.1.20".into(), port: 443 };
        let admitted = admit(&policy("192.168.1.20"), "webfetch", &destination)
            .await
            .expect("literal IP grant authorizes its exact address");
        assert_eq!(admitted.addresses, [SocketAddr::from(([192, 168, 1, 20], 443))]);
        assert!(admit(&policy("192.168.1.21"), "webfetch", &destination).await.is_err());
        assert!(admit(&policy("192.168.1.20"), "browser", &destination).await.is_err());

        let ipv6 = NetworkDestination { host: "[fd00::2]".into(), port: 443 };
        let admitted = admit(&policy("fd00::2"), "webfetch", &ipv6)
            .await
            .expect("bracketed IPv6 URL host matches its exact literal grant");
        assert_eq!(admitted.addresses, [SocketAddr::new("fd00::2".parse().unwrap(), 443)]);
    }

    #[test]
    fn rejects_url_shaped_destination_hosts() {
        for host in ["https://example.test", "user@example.test", "example.test/path"] {
            let destination = NetworkDestination { host: host.into(), port: 443 };
            assert!(validate_destination(&destination).is_err());
        }
        assert!(
            validate_destination(&NetworkDestination {
                host: Ipv4Addr::LOCALHOST.to_string(),
                port: 0,
            })
            .is_err()
        );
    }
}
