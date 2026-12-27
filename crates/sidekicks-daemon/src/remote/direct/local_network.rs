//! The status word follows the selected pair. A routed home subnet, a second NAT or a hairpin
//! may read as internet, and a wide VPN prefix as local. This never decides access or routing.

use std::net::{IpAddr, SocketAddr};

use ipnet::IpNet;
use sidekicks_contracts::channel::direct_path::ChannelPath;
use sidekicks_platforms::NetworkReading;

/// A base socket alone cannot distinguish an unchanged address from one rewritten by a NAT.
#[derive(Clone, Copy)]
pub(super) struct SelectedPair {
    pub(super) local: SocketAddr,
    pub(super) remote: SocketAddr,
    pub(super) local_host: Option<bool>,
}

impl SelectedPair {
    pub(super) fn path(self, network: &NetworkReading, remote_host: bool) -> ChannelPath {
        // A peer-reflexive address counts as host only at the exact signaled endpoint.
        if self.local_host == Some(true)
            && remote_host
            && shares_subnet(network, self.local.ip(), self.remote.ip())
        {
            ChannelPath::DirectLocalNetwork
        } else {
            ChannelPath::DirectInternet
        }
    }
}

/// Compare only prefixes belonging to the interface address the socket actually used.
pub(super) fn shares_subnet(network: &NetworkReading, local: IpAddr, other: IpAddr) -> bool {
    network.addresses.iter().any(|address| {
        address.ip == local
            && IpNet::new(local, address.prefix_len).is_ok_and(|subnet| subnet.contains(&other))
    })
}
