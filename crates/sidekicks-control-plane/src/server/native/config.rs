//! Parse the relay listener and its trusted HTTP edge before opening a socket.

use std::env;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use sidekicks_contracts::machine::zone::MachineZone;

use super::Result;
use crate::account::settings::{RELYING_PARTY_ID, RELYING_PARTY_ORIGINS, read_origin};
use crate::server::gate::{BOOTSTRAP_ENABLED_KEY, ENVIRONMENT_KEY, check_request_gates};
use crate::server::public_destination;

#[derive(Parser)]
#[command(
    version,
    about = "Serve an AI Sidekicks relay behind a trusted TLS proxy."
)]
pub(super) struct Arguments {
    #[command(subcommand)]
    pub(super) action: Option<Action>,
    /// Allow a plaintext loopback listener for local development.
    #[arg(long)]
    relay_no_tls: bool,
    /// Expose a listener even if it has no trusted TLS front.
    #[arg(long)]
    insecure: bool,
    /// The front is configured to accept TLS 1.2 as well as TLS 1.3.
    #[arg(long)]
    legacy_tls12: bool,
}

#[derive(Subcommand)]
pub(super) enum Action {
    /// Create first-run keys when absent. Never replace an existing key.
    FirstRun,
    /// Restore the local account backup only with the relay stopped and no account file.
    Restore,
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Public,
    Lan,
}

pub(super) struct Deployment {
    pub(super) host: String,
    pub(super) bind: SocketAddr,
    pub(super) stun: SocketAddr,
    pub(super) edge: Edge,
    pub(super) public_addresses: Vec<IpAddr>,
    pub(super) json: bool,
    pub(super) relay_no_tls: bool,
}

pub(super) enum Edge {
    Caddy {
        bind: SocketAddr,
        target: SocketAddr,
        certificate: Option<PathBuf>,
        mode: Mode,
        legacy: bool,
    },
    Local,
    Insecure,
}

impl Deployment {
    pub(super) fn read(args: &Arguments) -> Result<Self> {
        let bind = socket("RELAY_BIND", SocketAddr::from(([0, 0, 0, 0], 8787)))?;
        let proxy = setting("TRUSTED_TLS_PROXY")?
            .map(|value| value.parse::<IpAddr>().map(|ip| ip.to_canonical()))
            .transpose()
            .map_err(|_error| "TRUSTED_TLS_PROXY must name Caddy's exact IP address.")?;
        let insecure = switch("INSECURE")? || args.insecure;
        let legacy = switch("LEGACY_TLS12")? || args.legacy_tls12;
        if args.relay_no_tls && !bind.ip().to_canonical().is_loopback() {
            return Err(
                format!("--relay-no-tls is only for loopback. RELAY_BIND is {bind}.").into(),
            );
        }
        let mode = match setting("DEPLOY_MODE")?.as_deref() {
            None | Some("public") => Mode::Public,
            Some("lan") => Mode::Lan,
            Some(_) => return Err("DEPLOY_MODE must be public or lan.".into()),
        };
        let edge = match proxy {
            Some(_) if insecure || args.relay_no_tls => {
                return Err("Remove the plaintext override when using TRUSTED_TLS_PROXY.".into());
            }
            Some(address) => {
                if address.is_unspecified() || address.is_multicast() {
                    return Err("TRUSTED_TLS_PROXY must be a single unicast IP address.".into());
                }
                let target = socket("CADDY_TLS_TARGET", SocketAddr::new(address, 8443))?;
                if target.ip().to_canonical() != address || target.port() == 0 {
                    return Err("CADDY_TLS_TARGET must use TRUSTED_TLS_PROXY and a nonzero port.".into());
                }
                let certificate = match mode {
                    Mode::Public => None,
                    Mode::Lan => Some(PathBuf::from(
                        env::var_os("CADDY_CERT_PATH")
                            .filter(|path| !path.is_empty())
                            .ok_or("Set CADDY_CERT_PATH to Caddy's public PEM certificate.")?,
                    )),
                };
                Edge::Caddy {
                    bind: socket("SNI_BIND", SocketAddr::new(bind.ip(), 443))?,
                    target,
                    certificate,
                    mode,
                    legacy,
                }
            }
            None if legacy => return Err("LEGACY_TLS12 requires a TLS front.".into()),
            None if insecure => Edge::Insecure,
            None if bind.ip().to_canonical().is_loopback() => Edge::Local,
            None => return Err(format!("RELAY_BIND={bind} is exposed without TLS. Set TRUSTED_TLS_PROXY to Caddy's IP address.").into()),
        };
        let host = setting("RELAY_HOSTNAME")?
            .ok_or("Set RELAY_HOSTNAME to the relay's DNS name.")?
            .to_ascii_lowercase();
        read_origin(|_| Some(host.clone()))
            .map_err(|_error| "RELAY_HOSTNAME must be a host without a scheme, port or path.")?;
        let stun = socket("STUN_BIND", SocketAddr::new(bind.ip(), 3478))?;
        if matches!(edge, Edge::Local) && !stun.ip().to_canonical().is_loopback() {
            return Err("STUN_BIND must also be loopback for local development.".into());
        }
        let json = match setting("BANNER_FORMAT")?.as_deref() {
            Some("json") => true,
            Some("text") | None => false,
            Some(_) => return Err("BANNER_FORMAT must be text or json.".into()),
        };
        check_request_gates(
            setting(BOOTSTRAP_ENABLED_KEY)?.as_deref(),
            setting(ENVIRONMENT_KEY)?.as_deref(),
        )?;
        let public_addresses = delegated_addresses(&host, &edge)?;
        check_host(&host, mode, !public_addresses.is_empty())?;
        Ok(Self {
            stun,
            public_addresses,
            host,
            bind,
            edge,
            json,
            relay_no_tls: args.relay_no_tls,
        })
    }

    /// DNS is opt-in. Both transports serve the delegated domain on port 53.
    pub(super) fn dns_bind(&self) -> Option<SocketAddr> {
        (!self.public_addresses.is_empty()).then(|| SocketAddr::new(self.bind.ip(), 53))
    }

    pub(super) fn public_setting(&self, name: &'static str) -> Option<String> {
        match name {
            RELYING_PARTY_ID => Some(self.host.clone()),
            RELYING_PARTY_ORIGINS => Some(format!("https://{}", self.host)),
            crate::account::aasa::APPLE_APP_IDENTIFIER
            | crate::account::settings::APNS_KEY_ID
            | crate::account::settings::APNS_TEAM_ID => env::var(name).ok(),
            _ => None,
        }
    }

    pub(super) fn proxy(&self) -> Option<IpAddr> {
        match self.edge {
            Edge::Caddy { target, .. } => Some(target.ip().to_canonical()),
            Edge::Local | Edge::Insecure => None,
        }
    }
}

/// Enabling DNS requires an explicit public address. Never derive one from the
/// bind address or from the host's resolver (which may depend on this server).
fn delegated_addresses(host: &str, edge: &Edge) -> Result<Vec<IpAddr>> {
    let mut addresses = Vec::new();
    for (name, ipv4) in [("RELAY_PUBLIC_IPV4", true), ("RELAY_PUBLIC_IPV6", false)] {
        if let Some(value) = setting(name)? {
            let ip = value
                .parse::<IpAddr>()
                .ok()
                .filter(|ip| ip.is_ipv4() == ipv4 && public_destination(*ip))
                .ok_or_else(|| {
                    format!("{name} must be a public unicast address of the indicated family.")
                })?;
            addresses.push(ip);
        }
    }
    if !addresses.is_empty() {
        if !matches!(
            edge,
            Edge::Caddy {
                mode: Mode::Public,
                ..
            }
        ) {
            return Err(
                "Delegated DNS requires DEPLOY_MODE=public and a trusted TLS front.".into(),
            );
        }
        MachineZone::relay_domain(host)
            .ok_or("RELAY_HOSTNAME must leave space for the machine's DNS challenge.")?;
    }
    Ok(addresses)
}

fn check_host(host: &str, mode: Mode, delegated: bool) -> Result<()> {
    let bare = host.trim_end_matches('.');
    if let Some(suffix) = ["localhost", "local", "home.arpa", "internal"]
        .into_iter()
        .find(|suffix| {
            bare == *suffix
                || bare
                    .strip_suffix(*suffix)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
    {
        return match mode {
            Mode::Lan => Ok(()),
            Mode::Public => Err(format!(
                "{host} ends in .{suffix}. Use DEPLOY_MODE=lan for a local name."
            )
            .into()),
        };
    }
    let addresses = match (host, 443).to_socket_addrs() {
        Ok(addresses) => addresses,
        // The authoritative listener may itself be needed to resolve this name.
        Err(_) if delegated => return Ok(()),
        Err(error) => {
            return Err(format!("Could not resolve RELAY_HOSTNAME={host}: {error}").into());
        }
    };
    let mut resolved = false;
    for address in addresses {
        resolved = true;
        let ip = address.ip().to_canonical();
        let range = match ip {
            IpAddr::V4(v4) if v4.is_private() => Some("RFC 1918"),
            IpAddr::V6(v6) if v6.is_unique_local() => Some("unique local"),
            IpAddr::V4(v4) if v4.is_link_local() => Some("link-local"),
            IpAddr::V6(v6) if v6.is_unicast_link_local() => Some("link-local"),
            _ if ip.is_loopback() => Some("loopback"),
            _ if ip.is_unspecified() || ip.is_multicast() => {
                return Err(
                    format!("RELAY_HOSTNAME={host} resolves to an unusable address {ip}.").into(),
                );
            }
            _ => None,
        };
        match (mode, range) {
            (Mode::Lan, None) => {
                return Err(format!(
                    "DEPLOY_MODE=lan cannot serve {host}, which resolves publicly to {ip}."
                )
                .into());
            }
            (Mode::Public, Some(range)) => {
                return Err(format!(
                    "DEPLOY_MODE=public cannot serve {host}, which resolves to {ip} ({range})."
                )
                .into());
            }
            _ => {}
        }
    }
    if !resolved && !delegated {
        return Err(format!("RELAY_HOSTNAME={host} resolved to no addresses.").into());
    }
    Ok(())
}

fn socket(name: &'static str, default: SocketAddr) -> Result<SocketAddr> {
    let Some(value) = setting(name)? else {
        return Ok(default);
    };
    value
        .parse()
        .map_err(|_error| format!("{name} must give an IP address and port.").into())
}

fn setting(name: &'static str) -> Result<Option<String>> {
    env::var_os(name)
        .map(|value| {
            value
                .into_string()
                .map_err(|_value| format!("{name} is not valid text.").into())
        })
        .transpose()
}

fn switch(name: &'static str) -> Result<bool> {
    match setting(name)?.as_deref() {
        None | Some("0") => Ok(false),
        Some("1") => Ok(true),
        Some(_) => Err(format!("{name} must be 0 or 1.").into()),
    }
}
