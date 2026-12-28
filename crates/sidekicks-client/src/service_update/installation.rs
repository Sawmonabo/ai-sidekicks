//! Keep the selected service open through publication and the first handshake.
//! The receipt names both images, so a rollback keeps the higher release number
//! without claiming that its binary is still installed.

use std::fs::File;
use std::io::{self, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::service::ServiceHold;
use sidekicks_platforms::wsl::{self, RuntimeArchive, RuntimeLibrary};
use sidekicks_platforms::{
    ConditionalWrite, CopyAccess, DaemonInstance, EntryIdentity, FileFacts, HeldFolder,
    PrivateFileLock, file_facts_of, file_mode_of, open_file_identity, real_path,
    write_file_atomically_while,
};
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::file::checked_file_digest;
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::outbound_http::download::ExpectedDigest;
use sidekicks_std::random_hex::random_hex;

use super::{MAX_PROGRAM_BYTES, PreparedUpdate, RuntimePair, archive_key, installed_version};
use crate::service_status::hold_stopped_data_folder;

const RECEIPT: &str = ".sidekicks-daemon-release.json";
const CHANGED: &str = "The installed service changed. Check for updates again.";

// Hash the installed service once per process, independent of guest launches.
static IMAGE: OnceLock<(FileFacts, Sha256Hex)> = OnceLock::new();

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
    pub(super) archives: Option<RuntimePair<Sha256Hex>>,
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

/// Exclude an account service that has started but has not opened its socket yet.
#[must_use]
pub struct StoppedService {
    _data: PrivateFileLock,
    _service: ServiceHold,
}

struct ArchiveFile {
    name: PathBuf,
    file: File,
    facts: FileFacts,
    created: bool,
}

/// Hold both the account and its data folder through installation or rollback.
pub fn hold_stopped() -> io::Result<StoppedService> {
    let service = ServiceHold::take(&DaemonInstance::Account)?.ok_or_else(changed)?;
    let lock = hold_stopped_data_folder(&service_data()?)?;
    Ok(StoppedService {
        _data: lock,
        _service: service,
    })
}

impl Release {
    fn uses_archive(&self, digest: &Sha256Hex) -> bool {
        self.archives
            .as_ref()
            .is_some_and(|pair| pair.glibc == *digest || pair.musl == *digest)
    }
}

impl Receipt {
    fn read(snapshot: &FileSnapshot) -> io::Result<Self> {
        let receipt: Self = serde_json::from_slice(&snapshot.bytes)?;
        if receipt.previous.version >= receipt.candidate.version
            || (wsl::CAN_HOST && receipt.previous.digest == receipt.candidate.digest)
            || (!wsl::CAN_HOST && receipt.previous.archives.is_some())
            || receipt.candidate.archives.is_some() != wsl::CAN_HOST
        {
            return Err(changed());
        }
        Ok(receipt)
    }

    // The atomic program rename is also the switch between runtime pairs. An
    // interruption before it or a rollback afterwards selects the previous pair.
    fn selected(
        &self,
        digest: &Sha256Hex,
        base: Option<SafeInt<1>>,
    ) -> io::Result<Option<&Release>> {
        if *digest == self.candidate.digest {
            Ok(Some(&self.candidate))
        } else if *digest == self.previous.digest {
            Ok(Some(&self.previous))
        } else if base.is_some_and(|base| base > self.candidate.version) {
            // The installer replaced the CLI and service together.
            Ok(None)
        } else {
            Err(changed())
        }
    }
}

/// Select the archive bound to this running service, including offline helper modes.
/// Blocks. Refuse an unknown image, malformed receipt or missing bundle.
pub fn runtime_archive(library: RuntimeLibrary) -> io::Result<RuntimeArchive> {
    let program = real_path(&std::env::current_exe()?)?;
    let parent = program.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let folder = HeldFolder::open(parent)?;
    if let Some(snapshot) = FileSnapshot::read_isolated(&folder, &parent.join(RECEIPT), 1024)? {
        let receipt = Receipt::read(&snapshot)?;
        let (file, facts) = open(&folder, &program)?;
        let (original, digest) = if let Some(image) = IMAGE.get() {
            image
        } else {
            let digest = image_digest(&file, facts, file_mode_of(&file)?)?;
            IMAGE.get_or_init(|| (facts, digest))
        };
        if facts != *original {
            return Err(changed());
        }
        if let Some(pair) = receipt
            .selected(digest, installed_version())?
            .and_then(|release| release.archives.as_ref())
        {
            let digest = match library {
                RuntimeLibrary::Glibc => &pair.glibc,
                RuntimeLibrary::Musl => &pair.musl,
            };
            let path = parent.join(archive_name(digest));
            drop(open(&folder, &path)?);
            return Ok(RuntimeArchive {
                path,
                digest: digest.clone(),
            });
        }
    }
    // Installer-supplied releases keep their original archive and checksum sidecars.
    let name = format!("{}.tar.gz", archive_key(library));
    let checksum = parent.join(format!("{name}.sha256"));
    let snapshot =
        FileSnapshot::read_isolated(&folder, &checksum, 1024)?.ok_or(io::ErrorKind::NotFound)?;
    let digest = std::str::from_utf8(&snapshot.bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        .strip_suffix(&format!("  {name}\n"))
        .and_then(|digest| Sha256Hex::new(digest.to_owned()))
        .ok_or_else(|| io::Error::other("The WSL archive checksum is invalid."))?;
    Ok(RuntimeArchive {
        path: parent.join(name),
        digest,
    })
}

fn archive_name(digest: &Sha256Hex) -> PathBuf {
    PathBuf::from(format!(".sidekicks-wsl-{}.tar.gz", digest.as_str()))
}

fn image_digest(file: &File, facts: FileFacts, mode: u32) -> io::Result<Sha256Hex> {
    checked_file_digest(file, facts, mode)?
        .and_then(Sha256Hex::new)
        .ok_or_else(changed)
}

impl Installation {
    pub(super) fn read(program: PathBuf, base: SafeInt<1>) -> io::Result<Self> {
        wsl::check_native_storage(&service_data()?)?;
        let parent = program.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let folder = HeldFolder::open(parent)?;
        let (original, facts) = open(&folder, &program)?;
        let mode = file_mode_of(&original)?;
        let digest = image_digest(&original, facts, mode)?;
        let receipt = FileSnapshot::read_isolated(&folder, &parent.join(RECEIPT), 1024)?;
        let recorded = receipt.as_ref().map(Receipt::read).transpose()?;
        let latest = recorded
            .as_ref()
            .map_or(base, |record| record.candidate.version.max(base));
        let current = recorded
            .as_ref()
            .map(|record| record.selected(&digest, Some(base)))
            .transpose()?
            .flatten()
            .cloned()
            .unwrap_or(Release {
                version: base,
                digest,
                archives: None,
            });
        Ok(Self {
            folder,
            program,
            original,
            facts,
            mode,
            receipt,
            current,
            latest,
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

    fn existing_archive(&self, digest: &Sha256Hex) -> io::Result<Option<ArchiveFile>> {
        let name = archive_name(digest);
        let Some((file, facts)) = self.folder.open_isolated_file(self.parent(), &name)? else {
            return Ok(None);
        };
        if facts.size > MAX_PROGRAM_BYTES
            || image_digest(&file, facts, file_mode_of(&file)?)? != *digest
        {
            return Err(changed());
        }
        Ok(Some(ArchiveFile {
            name,
            file,
            facts,
            created: false,
        }))
    }

    fn publish_archive(&self, source: &File, digest: &Sha256Hex) -> io::Result<ArchiveFile> {
        if let Some(existing) = self.existing_archive(digest)? {
            return Ok(existing);
        }
        let name = archive_name(digest);
        let file = self
            .folder
            .copy_file_while(
                &self.parent().join(&name),
                CopyAccess::Private {
                    require_clone_refusal: false,
                },
                None,
                |_, _| Ok(()),
                |file, _| copy_verified(source, file, digest),
                || self.verify(),
            )
            .map_err(io::Error::other)?
            .ok_or_else(changed)?;
        let facts = file_facts_of(&file)?;
        Ok(ArchiveFile {
            name,
            file,
            facts,
            created: true,
        })
    }

    // Retire superseded files before replacing their only ownership record.
    // The new receipt covers both the current and candidate pairs even if the
    // program rename then fails.
    fn prune_archives(&self, candidate: &Release) -> io::Result<()> {
        let Some(snapshot) = &self.receipt else {
            return Ok(());
        };
        let old = Receipt::read(snapshot)?;
        for pair in [old.previous.archives, old.candidate.archives]
            .into_iter()
            .flatten()
        {
            for digest in [pair.glibc, pair.musl] {
                if self.current.uses_archive(&digest) || candidate.uses_archive(&digest) {
                    continue;
                }
                if let Some(archive) = self.existing_archive(&digest)? {
                    self.verify()?;
                    if !snapshot.matches_isolated(&self.folder, &self.parent().join(RECEIPT))? {
                        return Err(changed());
                    }
                    self.remove_archive(&archive)?;
                }
            }
        }
        Ok(())
    }

    fn remove_archive(&self, archive: &ArchiveFile) -> io::Result<()> {
        if !self.folder.remove_regular_file_while(
            self.parent(),
            &archive.name,
            &archive.file,
            || Ok(file_facts_of(&archive.file)? == archive.facts),
        )? {
            return Err(changed());
        }
        Ok(())
    }

    fn replace(
        &self,
        replacing: &File,
        source: &File,
        expected: &Sha256Hex,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<EntryIdentity> {
        let mut identity = None;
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
                    copy_verified(source, file, expected)?;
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
            archives,
        } = self;
        let _hold = hold_stopped()?;
        installation.verify()?;
        let mut published = Vec::new();
        let replacement = (|| {
            if let (Some(pair), Some(expected)) = (&archives, &release.archives) {
                for (file, digest) in [(&pair.glibc, &expected.glibc), (&pair.musl, &expected.musl)]
                {
                    let archive = installation.publish_archive(file, digest)?;
                    published.push((archive, digest.clone()));
                }
            }
            installation.replace(&installation.original, &download, &release.digest, || {
                installation.prune_archives(&release)?;
                for (archive, _) in &published {
                    installation.folder.verify_record_target(
                        installation.parent(),
                        &archive.name,
                        Some(&archive.file),
                    )?;
                    if file_facts_of(&archive.file)? != archive.facts {
                        return Err(changed());
                    }
                }
                installation.record(&release)
            })
        })();
        let identity = replacement.inspect_err(|_| {
            // Never retire files if publication may already have selected them.
            if installation.verify().is_err() {
                return;
            }
            for (archive, digest) in &published {
                if !archive.created || installation.current.uses_archive(digest) {
                    continue;
                }
                if let Err(error) = installation.remove_archive(archive) {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "could not remove the unpublished WSL runtime archive"
                    );
                }
            }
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

fn copy_verified(mut source: &File, file: &mut File, expected: &Sha256Hex) -> io::Result<()> {
    source.rewind()?;
    let expected = ExpectedDigest::sha256_hex(expected.as_str()).ok_or_else(changed)?;
    let digest = copy_with_sha256(&mut source.take(MAX_PROGRAM_BYTES + 1), file, |_| {})?;
    if ExpectedDigest::Sha256(digest) != expected {
        return Err(changed());
    }
    Ok(())
}

fn open(parent: &HeldFolder, path: &Path) -> io::Result<(File, FileFacts)> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    parent
        .open_isolated_file(folder, name)?
        .filter(|(_, facts)| (1..=MAX_PROGRAM_BYTES).contains(&facts.size))
        .ok_or_else(changed)
}

fn service_data() -> io::Result<PathBuf> {
    Ok(std::env::home_dir()
        .ok_or(io::ErrorKind::NotFound)?
        .join(DAEMON_DATA_FOLDER_NAME))
}

fn changed() -> io::Error {
    io::Error::other(CHANGED)
}
