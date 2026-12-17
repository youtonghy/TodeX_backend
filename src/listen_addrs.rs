//! Resolves the addresses clients can use to reach the listener.
//!
//! Binding to an unspecified host (`0.0.0.0` / `::`) accepts connections on
//! every interface, but that host is not itself connectable. These helpers
//! expand it into concrete interface addresses so operators can see which IP
//! to enter on a device.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectAddress {
    /// Host as it appears in a URL authority (IPv6 is bracketed).
    pub host: String,
    /// Interface owning the address; `None` for an explicitly configured host.
    pub interface: Option<String>,
}

impl ConnectAddress {
    pub fn ws_url(&self, port: u16) -> String {
        format!("ws://{}:{port}/v2/ws", self.host)
    }
}

impl fmt::Display for ConnectAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.interface {
            Some(interface) => write!(f, "{} ({interface})", self.host),
            None => f.write_str(&self.host),
        }
    }
}

/// Returns the hosts clients can connect to for `bind_host`, preferred first.
///
/// An unspecified bind host expands to the addresses of every interface that
/// is up, ordered default-route IPv4 first, then other IPv4, then IPv6, with
/// loopback last. Virtual bridge and container interfaces (docker, libvirt,
/// podman, CNI, ...) are skipped, since other machines cannot reach them;
/// see [`is_virtual_bridge`]. Any other host is returned unchanged.
pub fn connect_addresses(bind_host: &str) -> io::Result<Vec<ConnectAddress>> {
    let host = bind_host.trim();
    let bind_ip = match host.parse::<IpAddr>() {
        Ok(ip) if ip.is_unspecified() => ip,
        Ok(ip) => {
            return Ok(vec![ConnectAddress {
                host: url_host(ip),
                interface: None,
            }])
        }
        Err(_) => {
            return Ok(vec![ConnectAddress {
                host: host.to_owned(),
                interface: None,
            }])
        }
    };
    let interfaces = if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|interface| interface.is_oper_up())
        .map(|interface| {
            let ip = interface.ip();
            (interface.name, ip)
        });
    Ok(select_addresses(bind_ip, interfaces, default_route_ipv4()))
}

/// Whether `host` (a bind address or a URL host, IPv6 optionally bracketed)
/// only reaches this machine: `localhost` or a loopback IP.
pub fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim().trim_matches(['[', ']']);
    normalized.eq_ignore_ascii_case("localhost")
        || normalized
            .parse::<IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

/// Whether `ip` belongs to this machine: loopback, or the address of one of
/// its interfaces. A connection from such an address was opened here, as by a
/// client that reaches the daemon at the machine's own LAN address.
pub(crate) fn is_own_address(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    ip.is_loopback()
        || if_addrs::get_if_addrs()
            .is_ok_and(|interfaces| interfaces.iter().any(|interface| interface.ip() == ip))
}

/// Local IPv4 address the OS would use for outbound traffic, if any.
///
/// Connecting a UDP socket only selects a route; no packet is sent.
pub fn default_route_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

fn select_addresses(
    bind_ip: IpAddr,
    interfaces: impl IntoIterator<Item = (String, IpAddr)>,
    primary: Option<Ipv4Addr>,
) -> Vec<ConnectAddress> {
    let mut interfaces: Vec<(String, IpAddr)> = interfaces.into_iter().collect();
    // The interface carrying the default route is kept whatever its name, so
    // a container's own `eth0` or an unusual host setup still lists it.
    let primary_interfaces: HashSet<String> = primary
        .map(IpAddr::V4)
        .map(|primary| {
            interfaces
                .iter()
                .filter(|(_, ip)| *ip == primary)
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default();
    interfaces.retain(|(name, _)| primary_interfaces.contains(name) || !is_virtual_bridge(name));
    let mut seen = HashSet::new();
    let mut candidates: Vec<(String, IpAddr)> = interfaces
        .into_iter()
        .filter(|(_, ip)| accepts(bind_ip, *ip) && is_connectable(*ip) && seen.insert(*ip))
        .collect();
    // Stable sort keeps the OS interface order within each group.
    candidates.sort_by_key(|(_, ip)| {
        (
            ip.is_loopback(),
            primary.map(IpAddr::V4) != Some(*ip),
            ip.is_ipv6(),
        )
    });
    candidates
        .into_iter()
        .map(|(name, ip)| ConnectAddress {
            host: url_host(ip),
            interface: Some(name),
        })
        .collect()
}

/// Interface name prefixes of virtual bridges and container links that only
/// this host (and its containers or VMs) can reach.
const VIRTUAL_BRIDGE_PREFIXES: [&str; 8] = [
    "veth", "virbr", "podman", "cni", "flannel", "cali", "lxcbr", "lxdbr",
];

/// Whether `name` is a virtual bridge or container interface: `docker0`, a
/// docker user network (`br-` and 12 lowercase hex digits), or one of
/// [`VIRTUAL_BRIDGE_PREFIXES`]. VPN interfaces (`tailscale0`, `utun*`,
/// `wg*`) are not: other devices on the VPN reach them.
fn is_virtual_bridge(name: &str) -> bool {
    let docker_network = name.strip_prefix("br-").is_some_and(|id| {
        id.len() == 12
            && id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    });
    name == "docker0"
        || docker_network
        || VIRTUAL_BRIDGE_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn accepts(bind_ip: IpAddr, ip: IpAddr) -> bool {
    match bind_ip {
        IpAddr::V4(_) => ip.is_ipv4(),
        // A `::` listener is dual-stack by default, except on Windows where
        // IPV6_V6ONLY defaults to on.
        IpAddr::V6(_) => ip.is_ipv6() || cfg!(not(windows)),
    }
}

fn is_connectable(ip: IpAddr) -> bool {
    // Link-local addresses are skipped: IPv6 ones need a zone id to be usable
    // and IPv4 ones only appear when DHCP failed.
    !ip.is_unspecified()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => !ip.is_link_local(),
            IpAddr::V6(ip) => !ip.is_unicast_link_local(),
        }
}

fn url_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str) -> (String, IpAddr) {
        (name.to_owned(), ip.parse().unwrap())
    }

    fn hosts(addresses: &[ConnectAddress]) -> Vec<&str> {
        addresses
            .iter()
            .map(|address| address.host.as_str())
            .collect()
    }

    #[test]
    fn recognizes_loopback_hosts() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.0.0.2"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("LocalHost"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("::"));
        assert!(!is_loopback_host("192.168.1.20"));
        assert!(!is_loopback_host("localhost.attacker.example"));
    }

    #[test]
    fn explicit_hosts_are_returned_unchanged() {
        assert_eq!(
            connect_addresses("192.168.1.20").unwrap(),
            vec![ConnectAddress {
                host: "192.168.1.20".to_owned(),
                interface: None,
            }]
        );
        assert_eq!(hosts(&connect_addresses("::1").unwrap()), ["[::1]"]);
        assert_eq!(
            hosts(&connect_addresses(" todex.local ").unwrap()),
            ["todex.local"]
        );
    }

    #[test]
    fn unspecified_ipv4_lists_reachable_ipv4_with_primary_first_and_loopback_last() {
        let interfaces = [
            iface("lo0", "127.0.0.1"),
            iface("en7", "10.0.0.5"),
            iface("en0", "192.168.1.20"),
            iface("en0", "fe80::1"),
            iface("en0", "2001:db8::20"),
            iface("en5", "169.254.10.2"),
            iface("en1", "192.168.1.20"),
        ];
        let addresses = select_addresses(
            "0.0.0.0".parse().unwrap(),
            interfaces,
            Some("192.168.1.20".parse().unwrap()),
        );

        assert_eq!(
            addresses,
            vec![
                ConnectAddress {
                    host: "192.168.1.20".to_owned(),
                    interface: Some("en0".to_owned()),
                },
                ConnectAddress {
                    host: "10.0.0.5".to_owned(),
                    interface: Some("en7".to_owned()),
                },
                ConnectAddress {
                    host: "127.0.0.1".to_owned(),
                    interface: Some("lo0".to_owned()),
                },
            ]
        );
        assert_eq!(addresses[0].to_string(), "192.168.1.20 (en0)");
        assert_eq!(addresses[0].ws_url(7345), "ws://192.168.1.20:7345/v2/ws");
    }

    #[test]
    fn unspecified_ipv6_lists_ipv6_and_dual_stack_ipv4() {
        let interfaces = [
            iface("lo0", "::1"),
            iface("en0", "2001:db8::20"),
            iface("en0", "fe80::1"),
            iface("en0", "192.168.1.20"),
        ];
        let addresses = select_addresses("::".parse().unwrap(), interfaces, None);

        let expected: &[&str] = if cfg!(windows) {
            &["[2001:db8::20]", "[::1]"]
        } else {
            &["192.168.1.20", "[2001:db8::20]", "[::1]"]
        };
        assert_eq!(hosts(&addresses), expected);
    }

    #[test]
    fn virtual_bridges_are_dropped_but_lan_and_vpn_interfaces_are_kept() {
        let interfaces = [
            iface("eth0", "10.1.0.4"),
            iface("docker0", "172.17.0.1"),
            iface("br-0123456789ab", "172.18.0.1"),
            iface("veth1a2b3c", "fe80::10"),
            iface("virbr0", "192.168.122.1"),
            iface("podman1", "10.89.0.1"),
            iface("cni0", "10.88.0.1"),
            iface("flannel.1", "10.244.0.0"),
            iface("cali12345", "10.244.0.1"),
            iface("lxcbr0", "10.0.3.1"),
            iface("lxdbr0", "10.10.10.1"),
            iface("tailscale0", "100.64.0.7"),
            iface("utun4", "10.8.0.2"),
            iface("wg0", "10.9.0.2"),
            iface("br0", "192.168.50.2"),
            iface("br-lan", "192.168.60.2"),
        ];
        let addresses = select_addresses(
            "0.0.0.0".parse().unwrap(),
            interfaces,
            Some("10.1.0.4".parse().unwrap()),
        );
        assert_eq!(
            hosts(&addresses),
            [
                "10.1.0.4",
                "100.64.0.7",
                "10.8.0.2",
                "10.9.0.2",
                "192.168.50.2",
                "192.168.60.2",
            ]
        );
        assert!(is_virtual_bridge("br-0123456789ab"));
        assert!(!is_virtual_bridge("br-0123456789AB"));
        assert!(!is_virtual_bridge("br-0123456789a"));
        assert!(!is_virtual_bridge("br-0123456789abc"));
    }

    #[test]
    fn the_default_route_interface_is_kept_even_when_named_like_a_bridge() {
        let interfaces = [
            iface("docker0", "172.17.0.1"),
            iface("docker0", "2001:db8::17"),
            iface("br-0123456789ab", "172.18.0.1"),
        ];
        let addresses = select_addresses(
            "::".parse().unwrap(),
            interfaces,
            Some("172.17.0.1".parse().unwrap()),
        );
        let expected: &[&str] = if cfg!(windows) {
            &["[2001:db8::17]"]
        } else {
            &["172.17.0.1", "[2001:db8::17]"]
        };
        assert_eq!(hosts(&addresses), expected);
    }
}

/// Headers a reverse proxy adds to name the client it forwards for.
const FORWARDING_HEADERS: [&str; 3] = ["forwarded", "x-forwarded-for", "x-real-ip"];

/// A request a reverse proxy forwarded: the TCP peer is the proxy, not the
/// client. Such a request is never treated as coming from this machine, even
/// over loopback (a reverse proxy on the same host makes every remote
/// client look local).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Forwarded {
    /// The client, when the proxy is one of `security.trusted_proxies`: the
    /// rightmost `X-Forwarded-For` entry, which that proxy appended.
    pub client: Option<IpAddr>,
}

/// Whether `headers` carry a forwarding header (any value).
pub(crate) fn has_forwarding_headers(headers: &axum::http::HeaderMap) -> bool {
    FORWARDING_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
}

/// The [`Forwarded`] of a request from `peer`: set on the request by the
/// sealed tunnel (whose inner request drops these headers), or read from
/// its own forwarding headers.
pub(crate) fn forwarded(
    headers: &axum::http::HeaderMap,
    extensions: &axum::http::Extensions,
    peer: Option<IpAddr>,
    trusted_proxies: &[IpAddr],
) -> Option<Forwarded> {
    if let Some(forwarded) = extensions.get::<Forwarded>() {
        return Some(*forwarded);
    }
    if !has_forwarding_headers(headers) {
        return None;
    }
    let trusted = peer.is_some_and(|peer| {
        trusted_proxies
            .iter()
            .any(|proxy| proxy.to_canonical() == peer.to_canonical())
    });
    let client = trusted
        .then(|| {
            headers
                .get_all("x-forwarded-for")
                .iter()
                .next_back()?
                .to_str()
                .ok()?
                .rsplit(',')
                .next()
                .map(|entry| entry.trim().trim_matches(['[', ']']))
                .and_then(|entry| entry.parse::<IpAddr>().ok())
        })
        .flatten();
    Some(Forwarded { client })
}

/// The address a request is attributed to (rate limits, pairing approvals):
/// the client a trusted proxy named, or else the TCP peer.
pub(crate) fn client_address(peer: IpAddr, forwarded: Option<Forwarded>) -> IpAddr {
    forwarded
        .and_then(|forwarded| forwarded.client)
        .unwrap_or(peer)
}

#[cfg(test)]
mod forwarding_tests {
    use super::*;
    use axum::http::{Extensions, HeaderMap};

    #[test]
    fn forwarded_requests_are_marked_and_only_trusted_proxies_name_the_client() {
        let proxy: IpAddr = "127.0.0.1".parse().unwrap();
        let mut headers = HeaderMap::new();
        let none = Extensions::new();
        assert_eq!(forwarded(&headers, &none, Some(proxy), &[proxy]), None);
        headers.append(
            "x-forwarded-for",
            "198.51.100.9, 203.0.113.7".parse().unwrap(),
        );
        // Untrusted: forwarded, but the header names nobody.
        assert_eq!(
            forwarded(&headers, &none, Some(proxy), &[]),
            Some(Forwarded { client: None })
        );
        let trusted = forwarded(&headers, &none, Some(proxy), &[proxy]);
        assert_eq!(
            client_address(proxy, trusted),
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
        // Other forwarding headers mark the request too.
        for name in ["forwarded", "x-real-ip"] {
            let mut headers = HeaderMap::new();
            headers.insert(name, "for=192.0.2.1".parse().unwrap());
            assert!(forwarded(&headers, &none, Some(proxy), &[]).is_some());
        }
        // Set by the tunnel on its inner request.
        let mut extensions = Extensions::new();
        extensions.insert(Forwarded { client: None });
        assert!(forwarded(&HeaderMap::new(), &extensions, Some(proxy), &[]).is_some());
    }
}
