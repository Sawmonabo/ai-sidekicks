//! Print only public startup facts. Never accept operator-supplied fingerprint strings.

use std::io::{self, Write as _};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use sidekicks_platforms::FolderArrivalWatch;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::outbound_http::certificate::ServerLeaf;

use super::Result;
use super::config::{Deployment, Edge, Mode};
use super::volume::Volume;

const FINGERPRINT: &str = "fingerprint.txt";

#[derive(Serialize)]
pub(super) struct Binds {
    pub(super) relay: SocketAddr,
    pub(super) stun: SocketAddr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) sni: Option<SocketAddr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dns: Option<SocketAddr>,
}

#[derive(Serialize)]
struct Banner {
    tls: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    bind: Binds,
    storage: &'static str,
    warnings: Vec<String>,
}

pub(super) async fn announce(config: Deployment, bind: Binds, volume: Arc<Volume>) -> Result<()> {
    if let Edge::Caddy {
        certificate: Some(path),
        ..
    } = &config.edge
    {
        tokio::time::timeout(Duration::from_secs(300), wait_for_leaf(path))
            .await
            .map_err(
                |_error| "No certificate appeared at CADDY_CERT_PATH within five minutes.",
            )??;
    }
    tokio::task::spawn_blocking(move || Banner::publish(&config, bind, &volume)).await?
}

// The TLS proxy publishes a complete leaf by rename into the mounted public directory.
// Arm the watch before the second look so a rename during startup cannot be lost.
async fn wait_for_leaf(path: &Path) -> io::Result<()> {
    if !tokio::fs::try_exists(path).await? {
        let folder = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut watch = FolderArrivalWatch::watch(folder).await?;
        while !tokio::fs::try_exists(path).await? {
            watch.next_arrivals().await?;
        }
    }
    Ok(())
}

impl Banner {
    fn publish(config: &Deployment, bind: Binds, volume: &Volume) -> Result<()> {
        let mut warnings = Vec::new();
        if config.relay_no_tls {
            warnings.push("--relay-no-tls leaves loopback HTTP traffic unencrypted.".to_owned());
        }
        let (tls, fingerprint) = match &config.edge {
            Edge::Caddy {
                certificate,
                mode,
                legacy,
                ..
            } => {
                if *legacy {
                    warnings.push("LEGACY_TLS12 permits TLS 1.2 at the front proxy.".to_owned());
                }
                let tls = match mode {
                    Mode::Lan => "Caddy internal CA (DEPLOY_MODE=lan)",
                    Mode::Public => "Caddy public CA (DEPLOY_MODE=public)",
                };
                (
                    tls,
                    certificate
                        .as_ref()
                        .map(|path| read_fingerprint(path, &config.host))
                        .transpose()?,
                )
            }
            Edge::Local => ("Off (loopback only)", None),
            Edge::Insecure => {
                warnings.push(format!(
                    "INSECURE is active on {}. Account and relay traffic has no transport encryption.",
                    bind.relay
                ));
                ("Off", None)
            }
        };
        let mut banner = Self {
            tls,
            fingerprint,
            bind,
            storage: "Private key files and local SQLite, no database listener",
            warnings,
        };
        let Some(fingerprint) = &banner.fingerprint else {
            return banner.print(config.json);
        };
        let saved = volume.snapshot(FINGERPRINT)?;
        if let Some(previous) = &saved {
            if previous.bytes == fingerprint.as_bytes() {
                return banner.print(config.json);
            }
            let prior = std::str::from_utf8(&previous.bytes).ok();
            let same_key = prior.and_then(|text| text.split_whitespace().next())
                == fingerprint.split_whitespace().next();
            banner.warnings.push(if same_key {
                "The certificate changed. Its public key is unchanged.".to_owned()
            } else {
                "The public key pin changed. Compare the new pin before trusting this certificate."
                    .to_owned()
            });
        }
        banner.print(config.json)?;
        volume.write(
            FINGERPRINT,
            fingerprint.as_bytes(),
            saved.as_ref().map(FileSnapshot::file),
        )
    }

    fn print(&self, json: bool) -> Result<()> {
        let mut output = io::stdout().lock();
        if json {
            serde_json::to_writer(&mut output, self)?;
            writeln!(output)?;
        } else {
            writeln!(output, "TLS: {}", self.tls)?;
            if let Some(fingerprint) = &self.fingerprint {
                writeln!(output, "Fingerprint: {fingerprint}")?;
            }
            writeln!(output, "Relay bind: {}", self.bind.relay)?;
            if let Some(sni) = self.bind.sni {
                writeln!(output, "TLS front: {sni}")?;
            }
            if let Some(dns) = self.bind.dns {
                writeln!(output, "DNS (UDP and TCP): {dns}")?;
            }
            writeln!(output, "STUN (UDP): {}", self.bind.stun)?;
            writeln!(output, "Storage: {}", self.storage)?;
            for warning in &self.warnings {
                writeln!(output, "WARNING: {warning}")?;
            }
        }
        output.flush()?;
        Ok(())
    }
}

// Read only the public leaf. Its issuer is Caddy's concern, as is proof of possession at TLS.
fn read_fingerprint(path: &Path, host: &str) -> Result<String> {
    let pem = FileSnapshot::read(path, 1024 * 1024, |_| Ok(()))
        .map_err(|error| format!("Cannot read CADDY_CERT_PATH: {error}"))?;
    let der = CertificateDer::from_pem_slice(&pem.bytes)
        .map_err(|_error| "CADDY_CERT_PATH must point to the public PEM certificate.")?;
    let parsed = ServerLeaf::parse(&der)?;
    parsed.check(&ServerName::try_from(host)?, UnixTime::now())?;
    let key = STANDARD.encode(parsed.spki_digest());
    let certificate = Sha256::digest(der.as_ref())
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    Ok(format!("SPKI={key} Certificate=SHA256:{certificate}"))
}
