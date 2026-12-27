//! The checkpoint copies: one file per content, named for the SHA-256 of its bytes in the owner's
//! `captures/copies` folder, so a content copied twice is kept once. A copy is a clone where the
//! volume makes one and a byte copy where it cannot; it is written under a temporary name, flushed,
//! and given its hash's name only whole, never over a copy already there. A copy already there is
//! verified without changing its bytes or modification time. Every keeper holds [`COPIES_LOCK`]
//! shared until a row names its copy, and the orphans walk removes none meanwhile.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek as _, Write};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    CopyAccess, HeldFolder, PathRules, RegularFileOpen, file_facts_of, file_mode_of,
    open_file_identity, open_regular_file,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::clone_open_file::clone_bytes;
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::keyed_lock::read_write::{KeyReadHold, KeyedReadWriteLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_workspace::git::is_checkout_path;
use sidekicks_workspace::git::turn_snapshot::capture_folder::CAPTURES_SEGMENT;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;

use super::put_back::LineCount;
use super::shadows::{CaptureRoot, ensure_capture_folder};

/// The folder under the captures folder that holds the copies.
const COPIES_SEGMENT: &str = "copies";

/// Each session's copies lock: held shared by every keeper of a copy or a clone, from before it
/// keeps it until the write of the row that names it returns, and exclusive by the orphans walk
/// while it reads the names again and removes what they leave unnamed. One hold per operation, the
/// copies lock taken before the command windows' shadow lock.
pub static COPIES_LOCK: LazyLock<KeyedReadWriteLock<SessionId>> =
    LazyLock::new(KeyedReadWriteLock::new);

/// Keep the sweep out until a copy is named or a retired clone is removed.
/// A canceled caller or failed operation leaves the session due another walk.
pub(super) struct PendingCopy {
    _hold: KeyReadHold<'static, SessionId>,
    unnamed: Option<SessionId>,
}

impl PendingCopy {
    pub(super) async fn start(session: SessionId) -> Self {
        Self {
            _hold: COPIES_LOCK.read(session).await,
            unnamed: Some(session),
        }
    }

    pub(super) fn finish(mut self) {
        self.unnamed = None;
    }
}

impl Drop for PendingCopy {
    fn drop(&mut self) {
        if let Some(session) = self.unnamed {
            mark_unnamed_keep_session(session);
        }
    }
}

/// Sessions where an interruption may have left a copy or clone unnamed.
static UNNAMED_KEEP_SESSIONS: LazyLock<Mutex<HashSet<SessionId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Marks `session_id` for the next orphans walk when a copy may have lost its last name.
pub(crate) fn mark_unnamed_keep_session(session_id: SessionId) {
    lock(&UNNAMED_KEEP_SESSIONS).insert(session_id);
}

/// Takes the sessions [`mark_unnamed_keep_session`] marked since the last take.
pub(crate) fn take_unnamed_keep_sessions() -> HashSet<SessionId> {
    mem::take(&mut *lock(&UNNAMED_KEEP_SESSIONS))
}

/// What keeping a copy names as its operation when cleaning up after it fails too.
const KEEPING: &str = "keeping a checkpoint copy";

/// An owner's folder of checkpoint copies. Every call blocks on the file system, so the caller
/// runs it off the async workers.
#[derive(Clone)]
pub struct CopyStore {
    /// The trusted root on this disk, including a guest's mounted data root.
    data: CaptureRoot,
    /// `<owner>/captures/copies`.
    folder: PathBuf,
    /// Shared by the disk workers recording a window.
    held: Arc<HeldFolder>,
}

/// What stood at a path a copy was asked of.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FileCopyOutcome {
    /// A regular file, whose bytes were kept.
    Copied {
        /// The SHA-256 its copy is named for.
        hash: Sha256Hex,
        /// Its permission bits as a Unix mode (the low twelve), which a put-back gives it again.
        mode: u32,
        /// The lines in the copy, including its last line if unterminated.
        line_count: u64,
    },
    /// Nothing: the path, or a folder on its way, was not found.
    Gone {
        /// The creation mode inferred from the nearest existing parent,
        /// when its filesystem can establish it.
        creation_mode: Option<u32>,
    },
    /// A link, which was not followed.
    Link,
    /// A pipe, a socket, a device or a folder.
    SpecialFile,
}

/// Why a copy could not be kept. An unconfirmed publication may leave a
/// complete unnamed copy for the next orphan walk.
#[derive(Debug, thiserror::Error)]
pub enum FileCopyError {
    /// Selection, reading, verification or the directory flush failed.
    #[error("the checkpoint copy could not be made")]
    Io(#[source] io::Error),
    /// Staging or publishing failed, including any failure to remove the payload.
    #[error("the checkpoint copy could not be kept")]
    TemporaryFile(#[source] CleanupFailures<io::Error>),
}

impl CopyStore {
    /// Hold this session's copies directory below the trusted data root, creating
    /// missing private folders. Fail on links, mount crossings or displacement.
    pub fn open(data: RemovalRoot, session: SessionId) -> io::Result<Self> {
        Self::open_at(CaptureRoot::Native(data), session)
    }

    /// Check the store selected by the worker before creating any folder.
    pub(super) fn open_at(data: CaptureRoot, session: SessionId) -> io::Result<Self> {
        data.verify()?;
        let folder = copies_folder(&session_storage_folder(data.path(), &session));
        let held = ensure_capture_folder(&data, &folder)?;
        Ok(Self {
            data,
            folder,
            held: Arc::new(held),
        })
    }

    fn require_folder(&self) -> io::Result<()> {
        let _selected = self.data.open_folder(&self.folder)?;
        self.held.require_named_entry(&self.folder)
    }

    /// Keep the original from the admitted checkout. File tools limit their paths
    /// to its execution folder, while a patch may span the checkout. Fails on a
    /// changed binding or file. A link anywhere below the root is never followed.
    pub fn keep_file_copy(
        &self,
        source: &CheckoutSource,
        path: &Path,
    ) -> Result<(PathBuf, FileCopyOutcome), FileCopyError> {
        let root = &source.checkout_root;
        let Ok(relative) = path.strip_prefix(root) else {
            return Err(FileCopyError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The file is outside the checkout",
            )));
        };
        if !root.is_absolute() || !is_checkout_path(relative) {
            return Err(FileCopyError::Io(io::ErrorKind::InvalidInput.into()));
        }
        source.require_original().map_err(FileCopyError::Io)?;
        let outcome = self.keep_relative(root, relative, || source.require_original())?;
        if !matches!(&outcome, FileCopyOutcome::Copied { .. }) {
            source.require_original().map_err(FileCopyError::Io)?;
        }
        self.data.verify().map_err(FileCopyError::Io)?;
        let parent = path.parent().expect("a checked file path");
        Ok((parent.to_owned(), outcome))
    }

    fn keep_relative(
        &self,
        root: &Path,
        relative: &Path,
        require_original: impl Fn() -> io::Result<()>,
    ) -> Result<FileCopyOutcome, FileCopyError> {
        let file = match open_regular_file(root, relative) {
            Ok(RegularFileOpen::Opened(file)) => file,
            Ok(RegularFileOpen::Gone) => {
                let creation_mode = HeldFolder::creation_mode_beneath(
                    root,
                    relative,
                    PathRules::WRITABLE_FILE_MODE,
                )
                .map_err(FileCopyError::Io)?;
                return Ok(FileCopyOutcome::Gone { creation_mode });
            }
            Ok(RegularFileOpen::Link) => return Ok(FileCopyOutcome::Link),
            Ok(RegularFileOpen::SpecialFile) => return Ok(FileCopyOutcome::SpecialFile),
            Err(error) => return Err(FileCopyError::Io(error)),
        };
        let facts = file_facts_of(&file).map_err(FileCopyError::Io)?;
        let mode = file_mode_of(&file).map_err(FileCopyError::Io)?;
        let validate = || {
            require_original()?;
            if file_facts_of(&file)? != facts
                || !matches!(open_regular_file(root, relative)?,
                    RegularFileOpen::Opened(named)
                        if file_facts_of(&named)? == facts && file_mode_of(&named)? == mode)
            {
                return Err(io::Error::other("The file changed while it was copied"));
            }
            Ok(())
        };
        let (hash, line_count) = hash_file(&file, facts.size).map_err(FileCopyError::Io)?;
        self.publish_file(&file, &hash, facts.size, validate)?;
        Ok(FileCopyOutcome::Copied {
            hash,
            mode,
            line_count,
        })
    }

    /// Keep an existing original under a new owner, using the same clone,
    /// byte fallback and digest checks as capture. Never follow a link.
    pub(super) fn inherit(&self, parent: SessionId, hash: &Sha256Hex) -> Result<(), FileCopyError> {
        let folder = copies_folder(&session_storage_folder(self.data.path(), &parent));
        let held = self.data.open_folder(&folder).map_err(FileCopyError::Io)?;
        let name = Path::new(hash.as_str());
        let (file, facts) = held
            .open_isolated_file(&folder, name)
            .map_err(FileCopyError::Io)?
            .ok_or(FileCopyError::Io(io::ErrorKind::NotFound.into()))?;
        let validate = || {
            held.verify_record_target(&folder, name, Some(&file))?;
            if file_facts_of(&file)? != facts {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        };
        validate().map_err(FileCopyError::Io)?;
        self.publish_file(&file, hash, facts.size, validate)
    }

    fn publish_file(
        &self,
        mut file: &File,
        hash: &Sha256Hex,
        size: u64,
        validate: impl Fn() -> io::Result<()>,
    ) -> Result<(), FileCopyError> {
        self.publish(
            hash,
            size,
            Some(file),
            |stage| {
                file.rewind()?;
                io::copy(&mut file.take(size), stage)?;
                Ok(())
            },
            validate,
        )
    }

    /// Keep the complete image and return its content name and line count.
    /// Fail on a damaged prior copy, displacement or a write error.
    pub fn keep_copy_from(&self, bytes: &[u8]) -> Result<(Sha256Hex, u64), FileCopyError> {
        let mut reader = bytes;
        let image = copy_hashing(&mut reader, &mut io::sink()).map_err(FileCopyError::Io)?;
        self.publish(
            &image.0,
            bytes.len() as u64,
            None,
            |stage| stage.write_all(bytes),
            || Ok(()),
        )?;
        Ok(image)
    }

    // An existing name, including a competing publication, needs independent
    // proof of its contents. A new copy must still be the exact staged file.
    fn publish(
        &self,
        hash: &Sha256Hex,
        size: u64,
        source: Option<&File>,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        validate: impl Fn() -> io::Result<()>,
    ) -> Result<(), FileCopyError> {
        let name = Path::new(hash.as_str());
        let open = || self.held.open_isolated_file(&self.folder, name);
        self.require_folder().map_err(FileCopyError::Io)?;
        let (file, facts) = if let Some(existing) = open().map_err(FileCopyError::Io)? {
            existing
        } else {
            let staged = self
                .held
                .copy_file_while(
                    &self.folder.join(name),
                    CopyAccess::Private {
                        require_clone_refusal: true,
                    },
                    source,
                    clone_bytes,
                    |copy, cloned| {
                        if !cloned {
                            write(copy)?;
                            copy.rewind()?;
                        }
                        let before = file_facts_of(copy)?;
                        if before.link_count != 1
                            || hash_file(copy, size)?.0 != *hash
                            || file_facts_of(copy)? != before
                        {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        Ok(())
                    },
                    || {
                        self.require_folder()?;
                        validate()
                    },
                )
                .map_err(|error| {
                    FileCopyError::TemporaryFile(CleanupFailures::new(
                        error.failure,
                        error.removal_failure.into_iter().collect(),
                        KEEPING,
                    ))
                })?;
            let (file, opened) = open()
                .map_err(FileCopyError::Io)?
                .ok_or_else(|| FileCopyError::Io(io::ErrorKind::NotFound.into()))?;
            if let Some(stage) = staged {
                if open_file_identity(&stage).map_err(FileCopyError::Io)? != opened.identity {
                    return Err(FileCopyError::Io(io::ErrorKind::InvalidData.into()));
                }
                drop(stage);
            }
            let facts = file_facts_of(&file).map_err(FileCopyError::Io)?;
            (file, facts)
        };
        let check_access = || {
            self.held
                .verify_record_target(&self.folder, name, Some(&file))
        };
        check_access().map_err(FileCopyError::Io)?;
        if facts.size != size
            || facts.link_count != 1
            || hash_file(&file, size).map_err(FileCopyError::Io)?.0 != *hash
        {
            return Err(FileCopyError::Io(io::ErrorKind::InvalidData.into()));
        }
        self.held.flush(&self.folder).map_err(FileCopyError::Io)?;
        self.require_folder().map_err(FileCopyError::Io)?;
        validate().map_err(FileCopyError::Io)?;
        check_access().map_err(FileCopyError::Io)?;
        if file_facts_of(&file).map_err(FileCopyError::Io)? != facts {
            return Err(FileCopyError::Io(io::ErrorKind::InvalidData.into()));
        }
        Ok(())
    }
}

// The source can change during capture. Never chase a growing file.
fn hash_file(file: &File, size: u64) -> io::Result<(Sha256Hex, u64)> {
    if file.metadata()?.len() != size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut reader = file.take(size);
    let image = copy_hashing(&mut reader, &mut io::sink())?;
    if reader.limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(image)
}

/// `<owner>/captures/copies`, the folder of `owner_folder`'s copies, made or not.
pub fn copies_folder(owner_folder: &Path) -> PathBuf {
    owner_folder.join(CAPTURES_SEGMENT).join(COPIES_SEGMENT)
}

// Writes every byte of `reader` to `writer` and counts the lines as they pass.
pub(super) fn copy_hashing(
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> io::Result<(Sha256Hex, u64)> {
    let mut count = LineCount::default();
    let digest = copy_with_sha256(reader, writer, |chunk| count.observe(chunk))?;
    let hash = Sha256Hex::new(base16ct::lower::encode_string(&digest))
        .expect("a SHA-256 in lowercase hex matches its pattern");
    Ok((hash, count.lines()))
}

#[cfg(test)]
pub(crate) mod tests;
