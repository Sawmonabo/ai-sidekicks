//! The one DNS zone an enrolled machine can prove and serve. Its opaque id never enters DNS.

use std::num::NonZeroU16;

use sha2::{Digest as _, Sha256};

use super::id::MachineId;
use crate::relay::{HOSTNAME_MAX_LEN, Hostname};

/// DNS-01 places its proof at this label under the machine's zone.
pub const CHALLENGE_PREFIX: &str = "_acme-challenge";

/// The first 128 bits of the id digest, represented by 32 lower-case hex digits.
pub(crate) const LABEL_BYTES: usize = 16;

/// Reserve both the machine label and the DNS-01 owner within one hostname.
pub(crate) const RELAY_DOMAIN_MAX_LEN: usize =
    HOSTNAME_MAX_LEN - (2 * LABEL_BYTES + CHALLENGE_PREFIX.len() + 2);

/// The stable, single DNS label indexed by the relay when this machine opts in.
pub fn machine_label(machine_id: &MachineId) -> String {
    let digest = Sha256::digest(machine_id.as_str().as_bytes());
    base16ct::lower::encode_string(&digest[..LABEL_BYTES])
}

/// A fully qualified machine name without the trailing root dot.
pub struct MachineZone(String);

impl MachineZone {
    /// The same name for wildcard issuance, DNS and the browser's port host.
    pub fn new(machine_id: &MachineId, relay_host: &str) -> Option<Self> {
        let domain = Self::relay_domain(relay_host)?;
        Some(Self(format!("{}.{domain}", machine_label(machine_id))))
    }

    /// The delegated domain. Reserve space for the machine label and its longest owner,
    /// the DNS-01 challenge (longer than a five-digit port or a wildcard).
    pub fn relay_domain(host: &str) -> Option<&str> {
        let domain = host.strip_suffix('.').unwrap_or(host);
        if domain.len() > RELAY_DOMAIN_MAX_LEN
            || !domain.contains('.')
            || domain.bytes().any(|byte| byte.is_ascii_uppercase())
            || !matches!(url::Host::parse(domain), Ok(url::Host::Domain(_)))
        {
            return None;
        }
        Hostname::new(host.to_owned())?;
        Some(domain)
    }

    /// The name below which the machine can obtain its wildcard.
    pub fn name(&self) -> &str {
        &self.0
    }

    /// A shared port occupies one label of the wildcard.
    pub fn port_host(&self, port: NonZeroU16) -> String {
        format!("{port}.{}", self.name())
    }

    /// Parse only the canonical shared-port form in this relay's domain. The returned
    /// label still needs a current authorized enrollment before any connection is routed.
    pub fn split_port<'a>(host: &'a str, relay_host: &str) -> Option<(&'a str, NonZeroU16)> {
        let domain = Self::relay_domain(relay_host)?;
        let (port, label) = host
            .strip_suffix(domain)?
            .strip_suffix('.')?
            .split_once('.')?;
        let number = port.parse::<NonZeroU16>().ok()?;
        (number.to_string() == port && is_machine_label(label)).then_some((label, number))
    }
}

/// The wire spelling of a label that can name a machine.
pub fn is_machine_label(label: &str) -> bool {
    label.len() == 2 * LABEL_BYTES
        && label
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
