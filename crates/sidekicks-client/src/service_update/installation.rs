//! Keep the selected service open through publication and the first handshake.
//! The receipt names both images, so a rollback keeps the higher release number
//! without claiming that its binary is still installed.

use std::fs::File;
use std::io::{self, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::daemon::data::{DAEMON_DATA_FOLDER_NAME, DAEMON_LOCK_FILE_NAME};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::service::ServiceHold;
use sidekicks_platforms::{
    ConditionalWrite, CopyAccess, DaemonInstance, EntryIdentity, FileFacts, HeldFolder,
    PrivateFileLock, file_facts_of, file_mode_of, open_file_identity, write_file_atomically_while,
};
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::file::checked_file_digest;
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::outbound_http::download::ExpectedDigest;
use sidekicks_std::random_hex::random_hex;
use tokio_util::sync::CancellationToken;

use super::{MAX_PROGRAM_BYTES, PreparedUpdate};

const RECEIPT: &str = ".sidekicks-daemon-release.json";
const CHANGED: &str = "The installed service changed. Check for updates again.";

pub(super) struct Installation {
    folder: HeldFolder,
    program: PathBuf,
    original: File,
    facts: FileFacts,
    mode: u32,
    receipt: Option<FileSnapshot>,
    pub(super) current: Release,
    pub(super) latest: SafeInt<1>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Release {
    pub(super) version: SafeInt<1>,
    pub(super) digest: Sha256Hex,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    previous: Release,
    candidate: Release,
}

/// The selected service after replacement, still holding its previous program.
pub struct InstalledUpdate {
    installation: Installation,
    identity: EntryIdentity,
    digest: Sha256Hex,
}

impl Installation {
    pub(super) fn read(program: PathBuf, base: SafeInt<1>) -> io::Result<Self> {
        sidekicks_platforms::wsl::check_native_storage(&service_data()?)?;
        let parent = program.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let folder = HeldFolder::open(parent)?;
        let (original, facts) = open(&folder, &program)?;
        let mode = file_mode_of(&original)?;
        let digest = checked_file_digest(&original, facts, mode)?
            .and_then(Sha256Hex::new)
            .ok_or_else(changed)?;
        let receipt = FileSnapshot::read_isolated(&folder, &parent.join(RECEIPT), 1024)?;
        let (current, latest) = if let Some(snapshot) = &receipt {
            let Receipt {
                previous,
                candidate,
            } = serde_json::from_slice(&snapshot.bytes)?;
            let latest = candidate.version;
            if previous.version >= latest {
                return Err(changed());
            }
            if digest == candidate.digest {
                (candidate, latest)
            } else if digest == previous.digest {
                (previous, latest)
            } else if base > latest {
                // The installer replaced the CLI and service together.
                (
                    Release {
                        version: base,
                        digest,
                    },
                    base,
                )
            } else {
                return Err(changed());
            }
        } else {
            (
                Release {
                    version: base,
                    digest,
                },
                base,
            )
        };
        Ok(Self {
            folder,
            program,
            original,
            facts,
            mode,
            receipt,
            current,
            latest: latest.max(base),
        })
    }

    pub(super) fn identity(&self) -> EntryIdentity {
        self.facts.identity
    }

    pub(super) fn stage(&self) -> io::Result<File> {
        self.verify()?;
        if self.folder.replacement_access(&self.original)?.is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.folder.verify_record_target(
            self.parent(),
            Path::new(RECEIPT),
            self.receipt.as_ref().map(FileSnapshot::file),
        )?;
        let name = format!(".service-{}", random_hex(12).map_err(io::Error::other)?);
        self.folder.temporary_file(self.parent(), Path::new(&name))
    }

    fn parent(&self) -> &Path {
        self.program
            .parent()
            .expect("the program has a selected parent")
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        let (_, facts) = open(&self.folder, &self.program)?;
        if facts != self.facts || file_mode_of(&self.original)? != self.mode {
            return Err(changed());
        }
        Ok(())
    }

    fn record(&self, candidate: &Release) -> io::Result<()> {
        let path = self.parent().join(RECEIPT);
        let bytes = serde_json::to_vec(&Receipt {
            previous: self.current.clone(),
            candidate: candidate.clone(),
        })?;
        write_file_atomically_while(
            &path,
            &bytes,
            &self.folder,
            ConditionalWrite::Private(self.receipt.as_ref().map(FileSnapshot::file)),
            || {
                self.verify()?;
                self.receipt
                    .as_ref()
                    .map_or(Ok(true), |file| file.matches_isolated(&self.folder, &path))
            },
            |_| true,
        )
        .map_err(io::Error::other)?
        .ok_or_else(changed)?;
        Ok(())
    }

    fn replace(
        &self,
        replacing: &File,
        mut source: &File,
        expected: &Sha256Hex,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<EntryIdentity> {
        source.rewind()?;
        let mut identity = None;
        let expected = ExpectedDigest::sha256_hex(expected.as_str()).ok_or_else(changed)?;
        self.folder
            .copy_file_while(
                &self.program,
                CopyAccess::Exact {
                    mode: self.mode,
                    replacing: Some(replacing),
                },
                None,
                |_, _| Ok(()),
                |file, _| {
                    let digest =
                        copy_with_sha256(&mut source.take(MAX_PROGRAM_BYTES + 1), file, |_| {})?;
                    if ExpectedDigest::Sha256(digest) != expected {
                        return Err(changed());
                    }
                    identity = Some(open_file_identity(file)?);
                    Ok(())
                },
                check,
            )
            .map_err(io::Error::other)?
            .ok_or_else(changed)?;
        identity.ok_or_else(changed)
    }
}

impl PreparedUpdate {
    /// Replace the exact program after the service has closed. Block concurrent
    /// starts through publication. Fail on a competing launch, change or I/O error.
    pub fn install(self) -> io::Result<InstalledUpdate> {
        let Self {
            installation,
            release,
            download,
        } = self;
        let _hold = hold_stopped()?;
        installation.verify()?;
        let identity =
            installation.replace(&installation.original, &download, &release.digest, || {
                installation.record(&release)
            })?;
        Ok(InstalledUpdate {
            installation,
            identity,
            digest: release.digest,
        })
    }
}

impl InstalledUpdate {
    /// The published image to match against the process answering the handshake.
    pub fn identity(&self) -> EntryIdentity {
        self.identity
    }

    /// Restore the original bytes after a failed launch. Refuse to overwrite
    /// another installation or a running service. Block until the rename completes.
    pub fn rollback(self) -> io::Result<EntryIdentity> {
        let _hold = hold_stopped()?;
        let original = &self.installation;
        let (candidate, facts) = open(&original.folder, &original.program)?;
        if facts.identity != self.identity
            || checked_file_digest(&candidate, facts, original.mode)?.as_deref()
                != Some(self.digest.as_str())
        {
            return Err(changed());
        }
        original.replace(
            &candidate,
            &original.original,
            &original.current.digest,
            || {
                if file_facts_of(&candidate)? != facts {
                    return Err(changed());
                }
                Ok(())
            },
        )
    }
}

fn open(parent: &HeldFolder, path: &Path) -> io::Result<(File, FileFacts)> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    parent
        .open_isolated_file(folder, name)?
        .filter(|(_, facts)| (1..=MAX_PROGRAM_BYTES).contains(&facts.size))
        .ok_or_else(changed)
}

fn hold_stopped() -> io::Result<(ServiceHold, PrivateFileLock)> {
    let service = ServiceHold::take(&DaemonInstance::Account)?.ok_or_else(changed)?;
    let data = service_data()?;
    sidekicks_platforms::wsl::check_native_storage(&data)?;
    let path = data.join(DAEMON_LOCK_FILE_NAME);
    let lock = PrivateFileLock::acquire(
        &path,
        Instant::now() + Duration::from_secs(1),
        &CancellationToken::new(),
    )?;
    Ok((service, lock))
}

fn service_data() -> io::Result<PathBuf> {
    Ok(std::env::home_dir()
        .ok_or(io::ErrorKind::NotFound)?
        .join(DAEMON_DATA_FOLDER_NAME))
}

fn changed() -> io::Error {
    io::Error::other(CHANGED)
}
