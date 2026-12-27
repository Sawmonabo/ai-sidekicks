//! The native relay's private volume. A partial ceremony can never regenerate its keys.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use p256::elliptic_curve::Generate as _;
use p256::pkcs8::{EncodePrivateKey as _, LineEnding};
use pasetors::keys::{AsymmetricPublicKey, AsymmetricSecretKey, SymmetricKey};
use pasetors::paserk::{FormatAsPaserk, Id};
use pasetors::version4::V4;
use sidekicks_platforms::{ConditionalWrite, HeldFolder, PrivateFileLock};
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::FileSnapshot;
use tokio_util::sync::CancellationToken;

use super::Result;
use super::config::Deployment;
use crate::account::settings::{
    APNS_PRIVATE_KEY, AccountSettings, TOKEN_ENCRYPTION_KEY, TOKEN_SIGNING_KEY, VAPID_PRIVATE_KEY,
};

const COMPLETE: &str = "first-run.complete";
const SIGNING: &str = "token-signing-key.paserk";
const SEALING: &str = "token-encryption-key.paserk";
const VAPID: &str = "vapid-private-key.pem";
const APPLE: &str = "apns-private-key.p8";
const GENERATED: [&str; 3] = [SIGNING, SEALING, VAPID];
const MAX_KEY_BYTES: usize = 16 * 1024;

pub(super) struct Volume {
    pub(super) root: PathBuf,
    pub(super) folder: HeldFolder,
    _lock: PrivateFileLock,
}

impl Volume {
    pub(super) fn open() -> Result<Self> {
        let root = std::env::current_dir()?.join("data").join("trust");
        let lock = PrivateFileLock::acquire(
            &root.join("relay.lock"),
            Instant::now() + Duration::from_secs(1),
            &CancellationToken::new(),
        )
        .map_err(|error| {
            format!(
                "Cannot lock {}. Check its permissions and stop any other relay. {error}",
                root.display()
            )
        })?;
        let folder = HeldFolder::open(&root)?;
        Ok(Self {
            root,
            folder,
            _lock: lock,
        })
    }

    pub(super) fn snapshot(&self, name: &str) -> Result<Option<FileSnapshot>> {
        FileSnapshot::read_isolated_checked(
            &self.folder,
            &self.root.join(name),
            MAX_KEY_BYTES,
            |file| self.folder.verify_private_file(&self.root, file),
        )
        .map_err(|error| format!("Cannot read private file {name}: {error}").into())
    }

    pub(super) fn write(&self, name: &str, body: &[u8], previous: Option<&File>) -> Result<()> {
        write_and_flush_while(
            &self.root.join(name),
            body,
            &self.folder,
            ConditionalWrite::Private(previous),
            || Ok(true),
            || true,
        )?
        .ok_or_else(|| format!("The relay file {name} changed during publication."))?;
        Ok(())
    }

    pub(super) fn ensure_initialized(&self, first_run: bool) -> Result<()> {
        if let Some(done) = self.snapshot(COMPLETE)? {
            if done.bytes != b"complete\n" {
                return Err(format!(
                    "Invalid {}. Check this volume before starting.",
                    self.root.join(COMPLETE).display()
                )
                .into());
            }
            for name in GENERATED {
                if self.snapshot(name)?.is_none() {
                    return Err(format!("Restore the missing {name} before starting.").into());
                }
            }
            return Ok(());
        }
        let mut present = Vec::new();
        for name in GENERATED {
            match std::fs::symlink_metadata(self.root.join(name)) {
                Ok(_) => present.push(name),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if !present.is_empty() {
            return Err(format!(
                "Missing {}. Found {}. Existing keys will not be replaced.",
                self.root.join(COMPLETE).display(),
                present.join(", ")
            )
            .into());
        }
        if !first_run {
            return Err(format!(
                "Missing {}. Run first-run before starting the relay.",
                self.root.join(COMPLETE).display()
            )
            .into());
        }
        let seed = SigningKey::from_bytes(&random_bytes()?);
        let signing = AsymmetricSecretKey::<V4>::from(&seed.to_keypair_bytes())?;
        let public = AsymmetricPublicKey::<V4>::try_from(&signing)?;
        let sealing = SymmetricKey::<V4>::from(&random_bytes()?)?;
        let vapid = p256::ecdsa::SigningKey::try_generate()
            .map_err(|_error| "Could not create the Web Push signing key.")?;
        let signing_id = format!("Signing public key: {}", paserk(&public)?);
        let sealing_id = format!("Encryption key ID: {}", paserk(&Id::from(&sealing))?);
        let vapid_id = format!(
            "Web Push public key: {}",
            URL_SAFE_NO_PAD.encode(vapid.verifying_key().to_sec1_point(false).as_bytes())
        );
        let pem = vapid
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|_error| "Could not encode the Web Push key.")?;
        for (name, label, secret) in [
            (SIGNING, &signing_id, paserk(&signing)?),
            (SEALING, &sealing_id, paserk(&sealing)?),
            (VAPID, &vapid_id, pem.to_string()),
        ] {
            self.write(
                name,
                format!("# {label}\n{}\n", secret.trim_end()).as_bytes(),
                None,
            )?;
        }
        self.write(COMPLETE, b"complete\n", None)?;
        writeln!(
            io::stdout().lock(),
            "{signing_id}\n{sealing_id}\n{vapid_id}"
        )?;
        Ok(())
    }

    pub(super) fn settings(&self, deployment: &Deployment) -> Result<AccountSettings> {
        let signing = self.key(SIGNING)?;
        let sealing = self.key(SEALING)?;
        let vapid = self
            .key(VAPID)?
            .ok_or("The Web Push signing key is missing.")?;
        let apple = self.key(APPLE)?;
        Ok(AccountSettings::read(|name| match name {
            TOKEN_SIGNING_KEY => signing.clone(),
            TOKEN_ENCRYPTION_KEY => sealing.clone(),
            VAPID_PRIVATE_KEY => Some(vapid.clone()),
            APNS_PRIVATE_KEY => apple.clone(),
            _ => deployment.public_setting(name),
        })?)
    }

    fn key(&self, name: &str) -> Result<Option<String>> {
        let Some(snapshot) = self.snapshot(name)? else {
            return Ok(None);
        };
        let raw = std::str::from_utf8(&snapshot.bytes)
            .map_err(|_error| format!("Invalid key in {name}."))?;
        if matches!(name, VAPID | APPLE) {
            return Ok(Some(raw.to_owned()));
        }
        let data = raw
            .lines()
            .skip_while(|line| line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Some(data.trim().to_owned()))
    }
}

fn random_bytes() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_error| "Could not obtain random bytes from the operating system.")?;
    if bytes == [0; 32] {
        return Err("The operating system returned an unusable key.".into());
    }
    Ok(bytes)
}

fn paserk(key: &impl FormatAsPaserk) -> Result<String> {
    let mut value = String::new();
    key.fmt(&mut value)?;
    Ok(value)
}
