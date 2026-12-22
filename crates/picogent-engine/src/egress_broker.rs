//! Destination admission for daemon-mediated worker egress.
//!
//! This module decides whether one active execution may open a TCP connection
//! and pins hostname resolution to the addresses the daemon checked. It does
//! not provide the private transport, byte relay, or OS network isolation.

use neurust::permission::ToolAccessPolicy;
use neurust::tool::NetworkDestination;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};

const EGRESS_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The daemon's immutable authority for one worker execution. The tool name is
/// held here so the worker cannot select a different tool's egress grant.
pub struct ExecutionGrant<'a> {
    pub execution_id: &'a str,
    pub fence_generation: u64,
    pub tool: &'a str,
    pub policy: &'a ToolAccessPolicy,
}

/// A destination admitted by the active execution's immutable tool policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedDestination {
    pub requested_host: String,
    pub port: u16,
    pub addresses: Vec<SocketAddr>,
}

/// Check the exact tool/host/port grant, resolve on the daemon, and reject
/// hostname answers outside ordinary public unicast address space.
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

/// Handle one worker-private egress channel. The channel begins with one
/// bounded open request, receives a generic decision, then carries raw bytes
/// until either side closes the connection.
pub async fn serve_connection<C>(
    mut channel: C,
    execution: ExecutionGrant<'_>,
) -> Result<(), String>
where
    C: AsyncRead + AsyncWrite + Unpin,
{
    use neurust::tool::worker::{
        EgressOpenResponse, EgressOpenStatus, read_egress_open, write_egress_open_response,
    };

    let request = read_egress_open(&mut channel).await?;
    if request.execution_id != execution.execution_id
        || request.fence_generation != execution.fence_generation
    {
        return Err("egress open does not match the active execution fence".to_owned());
    }

    let remote = match tokio::time::timeout(EGRESS_OPEN_TIMEOUT, async {
        let destination = admit(execution.policy, execution.tool, &request.destination).await?;
        connect_pinned(&destination.addresses)
            .await
            .map_err(|()| "daemon could not connect to the granted destination".to_owned())
    })
    .await
    {
        Ok(Ok(stream)) => Some(stream),
        Ok(Err(_)) | Err(_) => None,
    };
    let status =
        if remote.is_some() { EgressOpenStatus::Connected } else { EgressOpenStatus::Denied };
    let response = EgressOpenResponse {
        protocol: neurust::tool::worker::PROTOCOL_VERSION,
        execution_id: request.execution_id.clone(),
        fence_generation: request.fence_generation,
        request_id: request.request_id.clone(),
        status,
    };
    write_egress_open_response(&mut channel, &request, &response).await?;
    if let Some(mut remote) = remote {
        tokio::io::copy_bidirectional(&mut channel, &mut remote)
            .await
            .map_err(|_| "egress stream relay failed".to_owned())?;
    }
    Ok(())
}

async fn connect_pinned(addresses: &[SocketAddr]) -> Result<tokio::net::TcpStream, ()> {
    for address in addresses {
        if let Ok(stream) = tokio::net::TcpStream::connect(address).await {
            return Ok(stream);
        }
    }
    Err(())
}

pub(crate) fn validate_destination(destination: &NetworkDestination) -> Result<(), String> {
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
        return Err("hostname resolves to a non-public or special-purpose address".to_owned());
    }
    Ok(())
}

fn is_allowed_hostname_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_allowed_hostname_ipv4(ip),
        IpAddr::V6(ip) => {
            let octets = ip.octets();
            let mapped_ipv4 = octets[..10] == [0; 10] && octets[10..12] == [0xff, 0xff];
            if mapped_ipv4 {
                return is_allowed_hostname_ipv4(Ipv4Addr::new(
                    octets[12], octets[13], octets[14], octets[15],
                ));
            }
            let well_known_nat64 = octets[..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0];
            if well_known_nat64 {
                return is_allowed_hostname_ipv4(Ipv4Addr::new(
                    octets[12], octets[13], octets[14], octets[15],
                ));
            }
            // The global-unicast aggregate includes protocol-assignment,
            // transition, documentation, and service-identifier ranges that
            // should not turn a hostname grant into access to special routes.
            let second_hextet = u16::from_be_bytes([octets[2], octets[3]]);
            let global_unicast = octets[0] & 0xe0 == 0x20;
            let ietf_protocol_assignment = octets[..2] == [0x20, 0x01] && second_hextet <= 0x01ff;
            let six_to_four = octets[..2] == [0x20, 0x02];
            let documentation = (octets[0] == 0x3f && octets[1] == 0xff && octets[2] & 0xf0 == 0)
                || octets[..4] == [0x20, 0x01, 0x0d, 0xb8];
            let segment_routing_sid = octets[..2] == [0x5f, 0x00];
            global_unicast
                && !ietf_protocol_assignment
                && !six_to_four
                && !documentation
                && !segment_routing_sid
                && !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_unique_local()
                && !ip.is_unicast_link_local()
        }
    }
}

fn is_allowed_hostname_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a != 0
        && !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        // Shared address space, protocol assignments, documentation, retired
        // relay space, benchmarking and reserved ranges are not ordinary
        // public unicast destinations.
        && !(a == 100 && (64..=127).contains(&b))
        && !(a == 192 && b == 0 && c == 0)
        && !(a == 192 && b == 88 && c == 99)
        && !(a == 192 && b == 0 && c == 2)
        && !(a == 198 && (b == 18 || b == 19))
        && !(a == 198 && b == 51 && c == 100)
        && !(a == 203 && b == 0 && c == 113)
        && a < 240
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
            sandbox_modes: Default::default(),
            allow_hardlink_writes: false,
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
        let mapped_loopback = SocketAddr::new("::ffff:127.0.0.1".parse().unwrap(), 443);
        assert!(validate_hostname_addresses(&[mapped_loopback]).is_err());
    }

    #[test]
    fn hostname_resolution_rejects_non_public_ipv4_special_ranges() {
        for address in [
            Ipv4Addr::new(0, 0, 0, 1),
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(192, 0, 2, 1),
            Ipv4Addr::new(198, 18, 0, 1),
            Ipv4Addr::new(203, 0, 113, 1),
        ] {
            assert!(!is_allowed_hostname_address(IpAddr::V4(address)));
        }
        assert!(is_allowed_hostname_address(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    #[test]
    fn hostname_resolution_rejects_ipv6_non_global_and_special_ranges() {
        for address in [
            "64:ff9b::c0a8:0101",   // IPv4 translation prefix carrying a private target.
            "64:ff9b:1::c0a8:0101", // Local-use translation prefix.
            "2001:db8::1",          // Documentation.
            "2001:2::1",            // Benchmarking.
            "2001::1",              // IETF protocol assignment / Teredo space.
            "2002:c0a8:0101::1",    // 6to4 carrying a private IPv4 address.
            "3fff::1",              // Documentation.
            "5f00::1",              // Segment-routing SID space.
            "fc00::1",              // Unique-local.
            "fe80::1",              // Link-local.
            "100::1",               // Discard-only.
        ] {
            let ip = address.parse().expect("valid IPv6 test address");
            assert!(
                !is_allowed_hostname_address(ip),
                "special-purpose hostname answer {address} must be denied"
            );
        }

        for address in [
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            "64:ff9b::101:101", // Well-known NAT64 address for public 1.1.1.1.
        ] {
            let ip = address.parse().expect("valid public IPv6 test address");
            assert!(
                is_allowed_hostname_address(ip),
                "public IPv6 address {address} must be allowed"
            );
        }
    }

    #[tokio::test]
    async fn literal_private_ip_requires_and_accepts_an_exact_ip_grant() {
        let destination = NetworkDestination { host: "192.168.1.20".into(), port: 443 };
        let admitted = admit(&policy("192.168.1.20"), "webfetch", &destination)
            .await
            .expect("literal IP grant authorizes its exact address");
        assert_eq!(admitted.addresses, [SocketAddr::from(([192, 168, 1, 20], 443))]);
        assert!(admit(&policy("192.168.1.21"), "webfetch", &destination).await.is_err());
        assert!(admit(&policy("192.168.1.20"), "network_tool", &destination).await.is_err());

        let ipv6 = NetworkDestination { host: "[fd00::2]".into(), port: 443 };
        let admitted = admit(&policy("fd00::2"), "webfetch", &ipv6)
            .await
            .expect("bracketed IPv6 URL host matches its exact literal grant");
        assert_eq!(admitted.addresses, [SocketAddr::new("fd00::2".parse().unwrap(), 443)]);
    }

    #[tokio::test]
    async fn private_channel_opens_only_the_daemon_granted_tool_and_relays_bytes() {
        use neurust::tool::worker::{
            EgressOpenRequest, EgressOpenStatus, PROTOCOL_VERSION, read_egress_open_response,
            write_egress_open,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

        let echo_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("test echo listener binds");
        let destination_port = echo_listener.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let (mut stream, _) = echo_listener.accept().await.expect("echo accepts connection");
            let mut bytes = [0; 4];
            stream.read_exact(&mut bytes).await.expect("echo reads request bytes");
            stream.write_all(&bytes).await.expect("echo returns request bytes");
        });

        let task_policy = ToolAccessPolicy {
            tools: Vec::new(),
            egress: vec![EgressGrant {
                tool: "webfetch".into(),
                host: Ipv4Addr::LOCALHOST.to_string(),
                ports: vec![destination_port],
            }],
            sandbox_modes: Default::default(),
            allow_hardlink_writes: false,
        };
        let execution_id = "exec_test".to_owned();
        let (mut worker, daemon) = duplex(4096);
        let broker = tokio::spawn(async move {
            serve_connection(
                daemon,
                ExecutionGrant {
                    execution_id: &execution_id,
                    fence_generation: 9,
                    tool: "webfetch",
                    policy: &task_policy,
                },
            )
            .await
        });

        let request = EgressOpenRequest {
            protocol: PROTOCOL_VERSION,
            execution_id: "exec_test".into(),
            fence_generation: 9,
            request_id: "open_test".into(),
            destination: NetworkDestination {
                host: Ipv4Addr::LOCALHOST.to_string(),
                port: destination_port,
            },
        };
        write_egress_open(&mut worker, &request).await.expect("worker asks daemon to open");
        let response = read_egress_open_response(&mut worker, &request)
            .await
            .expect("worker reads daemon decision");
        assert_eq!(response.status, EgressOpenStatus::Connected);

        worker.write_all(b"ping").await.expect("worker sends stream bytes");
        let mut echoed = [0; 4];
        worker.read_exact(&mut echoed).await.expect("worker receives relayed bytes");
        assert_eq!(&echoed, b"ping");
        worker.shutdown().await.expect("worker closes channel");
        broker.await.expect("broker task completes").expect("broker relay succeeds");
        echo.await.expect("echo task completes");
    }

    #[tokio::test]
    async fn expired_grant_fence_is_rejected_before_network_access() {
        use neurust::tool::worker::{EgressOpenRequest, PROTOCOL_VERSION, write_egress_open};
        use tokio::io::duplex;

        let task_policy = policy("127.0.0.1");
        let execution_id = "exec_expired".to_owned();
        let (mut worker, daemon) = duplex(4096);
        let broker = tokio::spawn(async move {
            serve_connection(
                daemon,
                ExecutionGrant {
                    execution_id: &execution_id,
                    fence_generation: 9,
                    tool: "webfetch",
                    policy: &task_policy,
                },
            )
            .await
        });

        let request = EgressOpenRequest {
            protocol: PROTOCOL_VERSION,
            execution_id: "exec_expired".into(),
            fence_generation: 8,
            request_id: "open_expired".into(),
            destination: NetworkDestination { host: "127.0.0.1".into(), port: 443 },
        };
        write_egress_open(&mut worker, &request).await.expect("worker writes stale grant");
        let error =
            broker.await.expect("broker task completes").expect_err("stale fence must be rejected");
        assert!(error.contains("active execution fence"));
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
