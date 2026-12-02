//! The readings of an address's host the daemon's OAuth calls share: a name as names are compared,
//! the literal address a host names and the IPv4 address an IPv6 one carries, and whether an
//! address is loopback, judged one way for the redirect receiver's owner-issued callback and for
//! the reach of a server's OAuth calls.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::Url;
use url::Host;

/// `host` as names are compared: lowercase, without a trailing dot.
pub(crate) fn normalized_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// The address `url` names as a literal host, or `None` for a name.
pub(crate) fn literal_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        Host::Ipv4(v4) => Some(IpAddr::V4(v4)),
        Host::Ipv6(v6) => Some(IpAddr::V6(v6)),
        Host::Domain(_) => None,
    }
}

/// The IPv4 address an IPv6 address carries: mapped, compatible, NAT64 (`64:ff9b::/96`) or 6to4
/// (`2002::/16`). Teredo and local NAT64 carry none here; the address filter blocks them by their
/// own prefixes.
pub(crate) fn embedded_ipv4(address: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = address.segments();
    let last_two = Ipv4Addr::from((u32::from(segments[6]) << 16) | u32::from(segments[7]));
    match segments {
        [0, 0, 0, 0, 0, 0xffff, ..] | [0x64, 0xff9b, 0, 0, 0, 0, ..] => Some(last_two),
        [0, 0, 0, 0, 0, 0, ..] if !address.is_loopback() && !address.is_unspecified() => {
            Some(last_two)
        }
        [0x2002, high, low, ..] => Some(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low))),
        _ => None,
    }
}

/// Whether `address` is loopback, an IPv4 address an IPv6 one carries judged as that address.
pub(crate) fn is_loopback_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => embedded_ipv4(v6).map_or_else(|| v6.is_loopback(), |v4| v4.is_loopback()),
    }
}

/// Whether `address`'s host is loopback: `localhost` or a name under it, compared as names are,
/// or a loopback literal, an IPv4 one an IPv6 address carries included.
pub(crate) fn is_loopback_address(address: &Url) -> bool {
    match address.host() {
        Some(Host::Domain(domain)) => {
            let host = normalized_host(domain);
            host == "localhost" || host.ends_with(".localhost")
        }
        Some(_) => literal_ip(address).is_some_and(is_loopback_ip),
        None => false,
    }
}
