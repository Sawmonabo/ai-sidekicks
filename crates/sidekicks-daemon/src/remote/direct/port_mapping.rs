//! One temporary UDP mapping for an away peer. The peer polls the lease alongside its socket
//! and commands, including while an old router grant is being returned.

use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::time::Duration;

use crab_nat::{InternetProtocol, PortMapping, PortMappingOptions, PortMappingType, TimeoutConfig};
use igd_next::aio::Gateway;
use igd_next::aio::tokio::{Tokio, search_gateway};
use igd_next::{AddPortError, GatewayIpVersion, PortMappingProtocol, SearchOptions};
use sidekicks_platforms::{NetworkReading, WallClock, WallClockTimer};
use tokio::sync::watch;
use tokio::time::timeout;

use super::local_network::shares_subnet;

const LEASE_SECONDS: u32 = 120;
// The daemon must be able to finish an in-flight grant and return it during shutdown.
const ROUTER_REQUEST: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MappingTarget {
    pub(super) base: SocketAddr,
    gateway: Ipv4Addr,
    port: NonZeroU16,
}

enum Lease {
    Nat(PortMapping),
    Upnp(Gateway<Tokio>),
}

type RouterError = Box<dyn Error + Send + Sync>;

impl MappingTarget {
    /// No IPv4 observation on either side means undecided. A matching address on any of the
    /// remote device's networks means it may already be home.
    pub(super) fn for_peer(
        network: &NetworkReading,
        base: SocketAddr,
        public: SocketAddr,
        remote: impl Iterator<Item = Ipv4Addr>,
    ) -> Option<Self> {
        let (IpAddr::V4(_), IpAddr::V4(public)) = (base.ip(), public.ip()) else {
            return None;
        };
        let mut addresses = remote.peekable();
        addresses.peek()?;
        if addresses.any(|address| address == public) {
            return None;
        }
        let gateway = network.gateways.iter().find_map(|gateway| match *gateway {
            IpAddr::V4(address) if shares_subnet(network, base.ip(), *gateway) => Some(address),
            IpAddr::V4(_) | IpAddr::V6(_) => None,
        })?;
        Some(Self {
            base,
            gateway,
            port: NonZeroU16::new(base.port())?,
        })
    }

    async fn acquire(
        self,
        desired: &watch::Receiver<Option<Self>>,
    ) -> Result<Option<Lease>, RouterError> {
        let options = PortMappingOptions {
            lifetime_seconds: Some(LEASE_SECONDS),
            timeout_config: Some(TimeoutConfig {
                initial_timeout: Duration::from_millis(250),
                max_retries: 1,
                max_retry_timeout: None,
            }),
            ..PortMappingOptions::default()
        };
        match PortMapping::new(
            self.gateway.into(),
            self.base.ip(),
            InternetProtocol::Udp,
            self.port,
            options,
        )
        .await
        {
            Ok(mapping) => return Ok(Some(Lease::Nat(mapping))),
            Err(error) => tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "PCP or NAT-PMP unavailable"
            ),
        }
        if desired.has_changed().unwrap_or(true) {
            return Ok(None);
        }
        // Discovery can receive other routers' advertisements. Only the watch's gateway on
        // the STUN base interface may receive a grant request.
        let mut search = SearchOptions::default();
        search.bind_addr = SocketAddr::new(self.base.ip(), 0);
        search.gateway_ip_version = GatewayIpVersion::V4;
        search.timeout = Some(ROUTER_REQUEST);
        let gateway = search_gateway(search).await?;
        if gateway.addr.ip() != IpAddr::V4(self.gateway)
            || !gateway.control_schema.contains_key("DeletePortMapping")
            || !gateway
                .control_schema
                .get("AddPortMapping")
                .is_some_and(|args| args.iter().any(|arg| arg == "NewLeaseDuration"))
            || desired.has_changed().unwrap_or(true)
        {
            return Ok(None);
        }
        match timeout(ROUTER_REQUEST, self.add_port(&gateway)).await? {
            Ok(()) => Ok(Some(Lease::Upnp(gateway))),
            // UPnP lifetime zero means permanent. Never retry a refusal with zero.
            Err(AddPortError::OnlyPermanentLeasesSupported) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn add_port(self, gateway: &Gateway<Tokio>) -> Result<(), AddPortError> {
        gateway
            .add_port(
                PortMappingProtocol::UDP,
                self.port.get(),
                self.base,
                LEASE_SECONDS,
                "AI Sidekicks",
            )
            .await
    }
}

/// Poll for the peer's whole lifetime. Closing the input ends renewal and waits for deletion.
/// A change during a grant still drains that operation and deletes the stale lease first.
pub(super) async fn maintain(
    mut desired: watch::Receiver<Option<MappingTarget>>,
    published: watch::Sender<Option<(MappingTarget, SocketAddr)>>,
) {
    while desired.changed().await.is_ok() {
        let current = *desired.borrow_and_update();
        let Some(target) = current else { continue };
        // A final unseen value also wakes changed() after the peer has gone.
        if desired.has_changed().is_err() {
            break;
        }
        let mut lease = match target.acquire(&desired).await {
            Ok(Some(lease)) => lease,
            Ok(None) => continue,
            Err(error) => {
                tracing::debug!(error = error.as_ref(), "router mapping unavailable");
                continue;
            }
        };
        if let Err(error) = lease.maintain(target, desired.clone(), &published).await {
            tracing::debug!(error = error.as_ref(), "router mapping ended");
        }
        published.send_replace(None);
        if let Err(error) = lease.delete(target).await {
            tracing::warn!(
                error = error.as_ref(),
                "could not delete temporary router mapping"
            );
        }
    }
}

impl Lease {
    async fn maintain(
        &mut self,
        target: MappingTarget,
        mut desired: watch::Receiver<Option<MappingTarget>>,
        published: &watch::Sender<Option<(MappingTarget, SocketAddr)>>,
    ) -> Result<(), RouterError> {
        let clock = WallClockTimer::new()?;
        while !desired.has_changed().unwrap_or(true) {
            let seconds = match self {
                Self::Nat(mapping) => mapping.lifetime(),
                Self::Upnp(_) => LEASE_SECONDS,
            };
            if seconds == 0 {
                break;
            }
            let renew_at = clock.now() + Duration::from_secs(u64::from(seconds)) / 2;
            let address = tokio::select! {
                _ = desired.changed() => break,
                address = self.external_address(target) => address?,
            };
            let IpAddr::V4(ip) = address.ip() else { break };
            if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
                break;
            }
            published.send_if_modified(|value| {
                let next = Some((target, address));
                if *value == next {
                    return false;
                }
                *value = next;
                true
            });
            while clock.now() < renew_at {
                clock.arm(renew_at)?;
                tokio::select! {
                    _ = desired.changed() => return Ok(()),
                    result = clock.wait() => result?,
                }
            }
            if desired.has_changed().unwrap_or(true) {
                break;
            }
            match self {
                Self::Nat(mapping) => mapping.renew().await?,
                Self::Upnp(gateway) => timeout(ROUTER_REQUEST, target.add_port(gateway)).await??,
            }
        }
        Ok(())
    }

    async fn external_address(&self, target: MappingTarget) -> Result<SocketAddr, RouterError> {
        let (ip, port) = match self {
            Self::Nat(mapping) => {
                let ip = match mapping.mapping_type() {
                    PortMappingType::Pcp { external_ip, .. } => external_ip.to_canonical(),
                    PortMappingType::NatPmp => {
                        let ip = crab_nat::natpmp::external_address(
                            mapping.gateway(),
                            Some(mapping.timeout_config),
                        )
                        .await?;
                        IpAddr::V4(ip)
                    }
                };
                (ip, mapping.external_port())
            }
            Self::Upnp(gateway) => (
                timeout(ROUTER_REQUEST, gateway.get_external_ip()).await??,
                target.port,
            ),
        };
        Ok(SocketAddr::new(ip, port.get()))
    }

    async fn delete(self, target: MappingTarget) -> Result<(), RouterError> {
        match self {
            Self::Nat(mapping) => mapping.try_drop().await.map_err(|(error, _)| error)?,
            Self::Upnp(gateway) => {
                timeout(
                    ROUTER_REQUEST,
                    gateway.remove_port(PortMappingProtocol::UDP, target.port.get()),
                )
                .await??;
            }
        }
        Ok(())
    }
}
