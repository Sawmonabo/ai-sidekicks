//! Git checks and merges a cloud diff only in private storage. Hold the admitted checkout
//! through the checkpoint, conditional publication and recording of the actual results.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use tokio::time::timeout;

use self::publication::Publication;
use crate::folder::canonical_path::folder_key;
use crate::git::process::{GIT_COMMAND_TIMEOUT, GitError, GitRunner};
use crate::git::turn_snapshot::capture::LARGE_FILE_BYTES;
use crate::git::turn_snapshot::folder_work::OwnerFolderWork;
use crate::git::turn_snapshot::source::CheckoutSource;

pub(crate) mod index;

mod publication;
mod scratch;

/// What kept a patch from applying.
#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    /// A call to Git failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Git could not apply the patch to any path.
    #[error("{0}")]
    Rejected(String),
    /// An unrepresentable path cannot be checkpointed or restored.
    #[error("the patch names a path that cannot be saved for undo")]
    Path,
    /// The path cannot be stored.
    #[error(transparent)]
    Text(#[from] TextError),
    /// The private index or checkout could not be read.
    #[error(transparent)]
    Read(#[from] io::Error),
}

/// A regular file in an admitted checkout or a completed private merge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchFile {
    /// SHA-256 over the actual working bytes, including any conflict markers.
    pub digest: String,
    /// Permissions to compare or publish, including the executable bits.
    pub mode: u32,
}

/// The exact checkpoint and result of a single planned change. Absence means a
/// missing file, never an inaccessible or unsupported entry.
#[derive(Clone, Serialize, Deserialize)]
pub struct PatchChange {
    /// The full name on the disk that owns the checkout.
    pub path: FilesystemPath,
    /// The path as Git reports it.
    pub name: FilesystemPath,
    /// What must still be there immediately before publication.
    pub before: Option<PatchFile>,
    /// What publication will leave there.
    pub after: Option<PatchFile>,
    /// Whether Git returned unmerged entries for this file.
    pub conflict: bool,
}

enum Pending {
    Native(Box<Publication>),
    Distribution(WslStream),
}

/// A completed private merge, kept until its checkpoint is durable.
pub struct CheckedPatch<'hold> {
    _hold: KeyHold<'hold, PathBuf>,
    pending: Option<Pending>,
    changes: Vec<PatchChange>,
    skipped: BTreeSet<FilesystemPath>,
}

impl<'hold> CheckedPatch<'hold> {
    /// Admit a checkout, then run Git on its owning machine. Fails before any
    /// publication if there are no safe changes or if a Git call cannot finish.
    pub async fn prepare(
        checkout_lock: &'hold KeyedLock<PathBuf>,
        git: &GitRunner,
        place: Option<&Place>,
        source: &CheckoutSource,
        diff: String,
    ) -> Result<Self, PatchError> {
        let root = &source.checkout_root;
        let hold = checkout_lock
            .acquire(folder_key(git, place, root).await?)
            .await;
        let (pending, changes, skipped) = if let Some(Place::Wsl(distribution)) = place {
            let request = crate::wsl::Request(crate::wsl::Work::PatchIndex(root.clone()));
            let mut stream = wsl::open(git.spawner(), distribution, &request).await?;
            timeout(wsl::CALL_DEADLINE, stream.reply(source))
                .await
                .map_err(io::Error::other)??;
            stream.reply_bytes(diff.as_bytes()).await?;
            let (changes, skipped) = timeout(
                GIT_COMMAND_TIMEOUT + wsl::CALL_DEADLINE,
                stream.read_reply(),
            )
            .await
            .map_err(io::Error::other)??;
            (Pending::Distribution(stream), changes, skipped)
        } else {
            let (publication, changes, skipped) =
                prepare_here(git, source, diff.into_bytes()).await?;
            (Pending::Native(Box::new(publication)), changes, skipped)
        };
        Ok(Self {
            _hold: hold,
            pending: Some(pending),
            changes,
            skipped,
        })
    }

    /// The files the daemon must checkpoint before allowing publication.
    pub fn changes(&self) -> &[PatchChange] {
        &self.changes
    }

    /// Only files the private merge would change need a checkpoint.
    pub fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.changes
            .iter()
            .map(|change| PathBuf::from(change.path.as_str()))
    }

    /// Receive a checked original in plan order. Only the daemon writes a
    /// checkpoint copy. Fail on a missing stream, short read or oversized file.
    pub async fn guest_original(
        &mut self,
        index: usize,
    ) -> io::Result<(PathBuf, Option<(u32, Bytes)>)> {
        let Some(Pending::Distribution(stream)) = &mut self.pending else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let change = self.changes.get(index).ok_or(io::ErrorKind::InvalidInput)?;
        let parent = timeout(wsl::CALL_DEADLINE, stream.read_reply()).await??;
        let file = if let Some(before) = &change.before {
            let bytes = stream.read_bytes_reply().await?;
            if bytes.len() as u64 > LARGE_FILE_BYTES {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            Some((before.mode, bytes))
        } else {
            None
        };
        Ok((parent, file))
    }

    /// Paths excluded before the private merge or ineligible for publication.
    pub fn skipped(&self) -> Vec<FilesystemPath> {
        self.skipped.iter().cloned().collect()
    }

    /// Publish at most once. Any uncertainty about a guest reply propagates to
    /// the caller without another merge or publication.
    pub async fn apply(
        &mut self,
        work: &OwnerFolderWork,
    ) -> Result<BTreeSet<FilesystemPath>, PatchError> {
        let pending = self
            .pending
            .take()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let missed = match pending {
            Pending::Native(publication) => {
                publication
                    .publish(self.changes.clone(), work, None)
                    .await?
            }
            Pending::Distribution(mut stream) => {
                // Do not authorize a delayed publisher unless it already holds
                // the index lock that recovery will test.
                timeout(wsl::CALL_DEADLINE, async {
                    stream.reply(&()).await?;
                    stream.read_reply::<()>().await
                })
                .await
                .map_err(io::Error::other)??;
                timeout(wsl::CALL_DEADLINE, async {
                    stream.reply(&()).await?;
                    stream.read_reply().await
                })
                .await
                .map_err(io::Error::other)??
            }
        };
        Ok(missed)
    }
}

/// Verify that no publisher holding the original checkout's index lock
/// can still write. Fail on contention or loss of the checkout binding.
pub async fn require_drained(
    git: &GitRunner,
    place: Option<&Place>,
    source: &CheckoutSource,
    work: &OwnerFolderWork,
) -> io::Result<()> {
    if let Some(Place::Wsl(distribution)) = place {
        let request = crate::wsl::Request(crate::wsl::Work::PatchDrain(Box::new(source.clone())));
        wsl::request(git.spawner(), distribution, &request).await
    } else {
        index::drained(git, source, work).await
    }
}

// The whole sequence, including every per-path check on a partial patch, has one deadline.
async fn prepare_here(
    git: &GitRunner,
    source: &CheckoutSource,
    diff: Vec<u8>,
) -> Result<(Publication, Vec<PatchChange>, BTreeSet<FilesystemPath>), PatchError> {
    timeout(GIT_COMMAND_TIMEOUT, async {
        source.verify_bound(git, None).await?;
        let prepared = scratch::merge(git, source, diff).await?;
        source.verify_bound(git, None).await?;
        Ok(prepared)
    })
    .await
    .map_err(io::Error::other)?
}

/// Keep all Git paths, scratch bytes and comparisons on the owning machine. The
/// guest publishes its own prepared plan only after the checkpoint acknowledgement.
pub(crate) async fn serve(
    git: &GitRunner,
    work: &OwnerFolderWork,
    root: &Path,
    mut stream: WslStream,
) -> io::Result<()> {
    let source: CheckoutSource = timeout(wsl::CALL_DEADLINE, stream.read_reply()).await??;
    if source.checkout_root != root {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let diff = stream.read_bytes_reply().await?;
    let (publication, changes, skipped) = prepare_here(git, &source, diff.to_vec())
        .await
        .map_err(io::Error::other)?;
    timeout(wsl::CALL_DEADLINE, stream.reply(&(&changes, skipped))).await??;
    publication
        .send_originals(&changes, work, &mut stream)
        .await?;
    timeout(GIT_COMMAND_TIMEOUT, stream.read_reply::<()>()).await??;
    let missed = publication
        .publish(changes, work, Some(&mut stream))
        .await?;
    timeout(wsl::CALL_DEADLINE, stream.reply(&missed)).await?
}
