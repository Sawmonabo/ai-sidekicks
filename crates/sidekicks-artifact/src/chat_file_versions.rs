//! Every file and folder written into a chat folder, kept as versions of its path's artifact: each
//! write a new manifest with the path's next version number, its bytes copied into the store as
//! they were at the write, so a later write never changes an earlier version.
//!
//! - A chat folder is held by every chat working in it, and its paths' versions are the folder's:
//!   one count per path whichever holder wrote it. A version is recorded once, on the chat whose
//!   tool made the write, else, for a write only the watch reports, on the folder's earliest live
//!   holder; that chat's log carries its `artifact.published`.
//! - The workspace's watch reports a path, not its bytes, and can merge two writes into one report,
//!   so each call of the agent's own file tool is kept too: its result claims what the file holds
//!   after it, a whole text or a patch over the newest stored version of the file it came from, and
//!   the claim is checked against the disk. A claim the disk holds keeps the disk's bytes; one the
//!   disk does not hold keeps its text in the disk file's form when a later call on the path
//!   explains the difference, and nothing otherwise. A path's tool writes land in the order their
//!   calls opened, and the watch's report of a path waits while a call on it is open, then reads
//!   the disk.
//! - A report whose bytes equal the path's newest version writes nothing, so a write a tool's call
//!   already kept, a restore and a repeated report add no version.
//! - A folder has one empty manifest until the path becomes a file. A change of entry kind
//!   always records a version, even when a file is empty.
//! - A file gone when its report is read was removed after the write: it writes no version.
//! - The writes of one path run one at a time, so its numbers follow the order the writes landed.
//! - A path outside a chat folder the tool's chat holds is no chat's write, and a project session's
//!   files are its changes, never versions.
//! - The instant the next start walks from is stored only once every write reported before it is
//!   recorded, a report held behind an open tool call included, so a crash never skips a write.

use std::collections::HashMap;
use std::error::Error;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::repo::folders::RepoMountOrigin;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::{Spawner, WallClock};
use sidekicks_provider::port::file_tool_write::settle_queue::ClaimHold;
use sidekicks_provider::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOpened, FileToolWriteOutcome, FileToolWritePort,
    FileToolWriteSettled,
};
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_std::utf8_stream::Utf8Check;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_workspace::folder::usage::{RepoFolderUsage, RepoFolderUsageError};
use sidekicks_workspace::git::worktree::occupancy::MountOccupancyReader;
use sidekicks_workspace::git::worktree::watch::WorkingFolderWatcher;
use sidekicks_workspace::managed::write_watcher::{
    ManagedWorkspaceWriteKind, ManagedWritesWatermark,
};
use sidekicks_workspace::managed::{ManagedFile, is_reported_folder};
use sidekicks_workspace::wsl::distribution_place;

use crate::detection::detect_media_type;
use crate::id::mint_artifact_id;
use crate::manifest_write::{ChatFolderPath, PublishedManifest, manifest_created_at};
use crate::payload_store::{ContentHash, PayloadStore, copy_checked};
use crate::publish::{SPOOL_FILE_MODE, new_spool_path, remove_spool};
use crate::refusals::ArtifactError;
use crate::validation::{ArtifactPipeline, SpooledPayload, file_name_metadata, keep_leading_bytes};

use self::folder::ChatFolder;
use self::reports::CaptureProgress;
use self::tool_claims::{ClaimReader, ClaimedVersion, claimed_version, compare_only};

mod folder;
mod reports;
mod tool_claims;

/// The media type a folder's manifest records.
pub(crate) const FOLDER_MEDIA_TYPE: &str = "inode/directory";

// Folder payloads and empty files have the same digest.
const NEWEST_VERSION_SQL: &str = "SELECT manifests.content_hash, refs.media_type
  FROM artifact_manifests AS manifests
  JOIN artifact_payload_refs AS refs ON refs.manifest_id = manifests.id
  WHERE manifests.repo_mount_id = @repoMountId AND manifests.workspace_path = @workspacePath
  ORDER BY manifests.version_number DESC LIMIT 1";

/// One path of one chat folder.
type WorkspacePath = (ChatFolder, ComposedText);

/// A file tool's call on a path, settled or still open, by the chat whose tool made it.
struct ToolCall {
    session_id: SessionId,
    path: PathBuf,
    outcome: Option<ReceivedOutcome>,
}

struct ReceivedOutcome {
    value: FileToolWriteOutcome,
    // The queue still owns these bytes when this call settles out of order.
    _hold: Option<ClaimHold>,
}

/// What one path holds back: its open and settled tool calls in the order they opened, and
/// whether a watch report came while one was open.
#[derive(Default)]
struct HeldPath {
    calls: Vec<ToolCall>,
    pending: usize,
    report: Option<ManagedWorkspaceWriteKind>,
}

/// The paths held behind open tool calls, with the caught-up instant their reports hold back.
#[derive(Default)]
struct HeldWrites {
    paths: HashMap<WorkspacePath, HeldPath>,
    // Find the original path even after a holder has left the chat or a lookup fails.
    open: HashMap<(SessionId, String), (WorkspacePath, usize)>,
    progress: HashMap<Option<WslPlace>, CaptureProgress>,
}

/// One write to record as a path's next version.
enum PathWrite {
    /// The path's bytes on disk now, as the watch reported a write.
    OnDisk(ManagedWorkspaceWriteKind),
    /// A tool's claim rebuilt in the disk file's form.
    ToolResult(ClaimReader),
    /// The private copy that matched a tool's claim.
    Spooled(Box<SpooledFile>),
}

/// Why a chat's write was not recorded as a version.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ChatFileVersionError {
    /// The store, the spool or the write refused or failed.
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    /// A second open would replace a call the intake has not settled.
    #[error("the file tool's call {call_id} is already open")]
    CallAlreadyOpen {
        /// The provider's own id of the call.
        call_id: String,
    },
    /// The chat folder's earliest live holder could not be read.
    #[error(transparent)]
    FolderUsage(#[from] RepoFolderUsageError),
    /// Several tool calls or their waiting disk report failed together.
    #[error(transparent)]
    Several(Box<SettleFailures<ChatFileVersionError>>),
}

/// The consumers notified once a chat file or batch has been recorded.
pub struct ChatFileVersionSignals {
    /// Advance only after every report up to this point has settled.
    pub watermark: Arc<dyn ManagedWritesWatermark>,
    /// A saved file can be open in a chat other than the one that wrote this version.
    pub folders: Weak<WorkingFolderWatcher>,
}

/// Records a chat's writes as versions of its paths' artifacts.
pub struct ChatFileVersions {
    appender: Arc<SessionEventAppender>,
    reads: Arc<DatabaseReadPool>,
    folder_usage: RepoFolderUsage,
    pipeline: Arc<ArtifactPipeline>,
    spawner: Spawner,
    clock: Arc<dyn WallClock>,
    held_writes: Mutex<HeldWrites>,
    /// Held per path while its next version is written, so its numbers follow its writes.
    path_lock: KeyedLock<WorkspacePath>,
    signals: ChatFileVersionSignals,
}

/// A claim ready to check against the disk, its patch's base found in the store.
enum ResolvedClaim {
    /// The file's whole text after the call.
    Text(String),
    /// A unified diff over the stored bytes at `base_hash`.
    Patch {
        base_hash: ContentHash,
        unified_diff: String,
        reconstruction_bytes: usize,
    },
}

/// A spooled copy of one write, with its length.
struct SpooledFile {
    payload: SpooledPayload,
    content_hash: ContentHash,
    size_bytes: SafeInt<0>,
}

/// What a copy into the spool counted as it went.
struct SpoolCopy {
    content_hash: ContentHash,
    leading_bytes: Vec<u8>,
    is_utf8: bool,
    size_bytes: SafeInt<0>,
}

impl ChatFileVersions {
    /// Stores chat writes through the same artifact pipeline as uploads.
    pub fn new(
        appender: Arc<SessionEventAppender>,
        reads: Arc<DatabaseReadPool>,
        occupancy: MountOccupancyReader,
        pipeline: Arc<ArtifactPipeline>,
        spawner: Spawner,
        clock: Arc<dyn WallClock>,
        signals: ChatFileVersionSignals,
    ) -> Self {
        Self {
            appender,
            folder_usage: RepoFolderUsage::new(Arc::clone(&reads), occupancy),
            reads,
            pipeline,
            spawner,
            clock,
            held_writes: Mutex::default(),
            path_lock: KeyedLock::new(),
            signals,
        }
    }

    // Holds the watch's reports of the call's path until the call settles.
    async fn open_call(&self, opened: FileToolWriteOpened) -> Result<(), ChatFileVersionError> {
        let Some(key) = self
            .workspace_path_of(opened.session_id, &opened.path)
            .await?
        else {
            return Ok(());
        };
        let mut held = self.lock_held_writes();
        let address = (opened.session_id, opened.call_id);
        if held.open.contains_key(&address) {
            return Err(ChatFileVersionError::CallAlreadyOpen { call_id: address.1 });
        }
        let path = held.paths.entry(key.clone()).or_default();
        let index = path.calls.len();
        path.calls.push(ToolCall {
            session_id: opened.session_id,
            path: opened.path,
            outcome: None,
        });
        path.pending += 1;
        held.open.insert(address, (key, index));
        Ok(())
    }

    // Wait for the last result before deciding whether a later write explains an earlier
    // mismatch. Settling retires the original call even when the chat no longer owns its path.
    async fn settle_call(
        &self,
        settled: FileToolWriteSettled,
        hold: Option<ClaimHold>,
    ) -> Result<(), ChatFileVersionError> {
        let address = (settled.session_id, settled.call_id);
        let Some((key, index)) = self.lock_held_writes().open.get(&address).cloned() else {
            // Calls outside the session's managed folders opened no claim.
            return Ok(());
        };
        let _path_hold = self.path_lock.acquire(key.clone()).await;
        let HeldPath { calls, report, .. } = {
            let mut held = self.lock_held_writes();
            if !held
                .open
                .get(&address)
                .is_some_and(|(k, i)| k == &key && *i == index)
            {
                return Ok(());
            }
            held.open.remove(&address);
            let path = held
                .paths
                .get_mut(&key)
                .expect("the open call holds its path");
            let call = &mut path.calls[index];
            if call.path.as_os_str() == settled.path.as_os_str() {
                call.outcome = Some(ReceivedOutcome {
                    value: settled.outcome,
                    _hold: hold,
                });
            }
            path.pending -= 1;
            if path.pending != 0 {
                return Ok(());
            }
            held.paths
                .remove(&key)
                .expect("the last call held its path")
        };
        let last_claim = calls.iter().rposition(|call| {
            matches!(
                call.outcome.as_ref().map(|result| &result.value),
                Some(FileToolWriteOutcome::Claimed(_))
            )
        });
        let mut results = Vec::new();
        let mut recorded_disk = false;
        for (index, call) in calls.into_iter().enumerate() {
            if let Some(result) = call.outcome
                && let FileToolWriteOutcome::Claimed(claim) = result.value
            {
                let explained = last_claim.is_some_and(|i| i > index);
                let result = self
                    .record_claim(&key, call.session_id, &call.path, claim, explained)
                    .await;
                recorded_disk = result.as_ref().is_ok_and(|recorded| *recorded);
                results.push(result.map(|_| ()));
            }
        }
        if let Some(kind) = report {
            // The last matching claim already read the disk after the held notice.
            let needs_read = !recorded_disk || kind != ManagedWorkspaceWriteKind::File;
            results.push(
                self.finish_due_report(&key, needs_read.then_some(kind))
                    .await,
            );
        }
        settle_all(results, "recording a chat file's writes")
            .map(|_| ())
            .map_err(|failure| match failure {
                SettleFailures::One(error) => error,
                many @ SettleFailures::Many { .. } => ChatFileVersionError::Several(Box::new(many)),
            })
    }

    // Only an admitted disk read also satisfies a waiting watch report. A rebuilt
    // claim represents earlier bytes and never substitutes for the current file.
    async fn record_claim(
        &self,
        key: &WorkspacePath,
        session_id: SessionId,
        original: &Path,
        claim: FileToolWriteClaim,
        is_explained: bool,
    ) -> Result<bool, ChatFileVersionError> {
        if self.workspace_path_of(session_id, original).await?.as_ref() == Some(key)
            && let Some(claim) = self.resolve_claim(key, session_id, claim).await?
            && let Some(write) = self.check_claim(key, claim, is_explained).await?
        {
            let recorded_disk = matches!(write, PathWrite::Spooled(_));
            self.record_version(key, session_id, write).await?;
            return Ok(recorded_disk);
        }
        Ok(false)
    }

    // What `claim` by `session_id`'s tool on `key` is checked against the disk with: its text, or
    // its patch with the stored file of the newest version of its base, the file a move came from
    // or else `key`; none when the base lies outside every chat folder the chat holds or has no
    // version.
    async fn resolve_claim(
        &self,
        key: &WorkspacePath,
        session_id: SessionId,
        claim: FileToolWriteClaim,
    ) -> Result<Option<ResolvedClaim>, ArtifactError> {
        let (base_path, unified_diff, reconstruction_bytes) = match claim {
            FileToolWriteClaim::Text(text) => return Ok(Some(ResolvedClaim::Text(text))),
            FileToolWriteClaim::Patch {
                base_path,
                unified_diff,
                reconstruction_bytes,
            } => (base_path, unified_diff, reconstruction_bytes),
        };
        let base_key = match base_path {
            Some(base_path) => match self.workspace_path_of(session_id, &base_path).await? {
                Some(base_key) => base_key,
                None => return Ok(None),
            },
            None => key.clone(),
        };
        Ok(self
            .read_newest_version(&base_key)
            .await?
            .filter(|(_, kind)| *kind == ManagedWorkspaceWriteKind::File)
            .map(|(base_hash, _)| ResolvedClaim::Patch {
                base_hash,
                unified_diff,
                reconstruction_bytes,
            }))
    }

    // Check exactly the bytes sent to storage. A local mismatch can stop before
    // copying the rest. A guest stream is compared on its single private copy.
    async fn check_claim(
        &self,
        key: &WorkspacePath,
        claim: ResolvedClaim,
        is_explained: bool,
    ) -> Result<Option<PathWrite>, ArtifactError> {
        let payloads = Arc::clone(&self.pipeline.payloads);
        let Some(text) = tokio::task::spawn_blocking(move || claim.text(&payloads)).await?? else {
            return Ok(None);
        };
        let guest = if let Some(distribution) = distribution_place(key.0.place.as_ref()) {
            let Some(file) = self.spool_guest(key, distribution).await? else {
                return Ok(None);
            };
            Some(file)
        } else {
            None
        };
        let spool_path = guest.as_ref().map_or_else(
            || new_spool_path(self.pipeline.admission.spool_folder()),
            |file| file.payload.spool_path.clone(),
        );
        let checked_path = spool_path.clone();
        let root = key.0.root.clone();
        let relative = PathBuf::from(key.1.as_str());
        let checked = tokio::task::spawn_blocking(move || {
            if let Some(copy) = guest {
                let file = open_guest_spool(&checked_path)?;
                let version = claimed_version(text, file, is_explained, compare_only)?;
                return Ok::<_, io::Error>((version, Some(copy)));
            }
            let Some(file) = ManagedFile::open(&root, &relative)? else {
                return Ok((ClaimedVersion::Nothing, None));
            };
            let mut copy = None;
            let version = claimed_version(text, file, is_explained, |input| {
                let copied = copy_into_spool(input, &checked_path)?;
                copy = Some(copied.at(checked_path));
                Ok(())
            })?;
            Ok((version, copy))
        })
        .await
        .map_err(ArtifactError::from)
        .and_then(|result| result.map_err(ArtifactError::from));
        let (version, copy) = match checked {
            Ok(result) => result,
            Err(error) => return Err(remove_spool(spool_path, error).await),
        };
        let write = match version {
            ClaimedVersion::Disk => {
                let copy = copy.expect("a matching file was copied");
                return Ok(Some(PathWrite::Spooled(Box::new(copy))));
            }
            ClaimedVersion::Rebuilt(reader) => Some(PathWrite::ToolResult(reader)),
            ClaimedVersion::Nothing => None,
        };
        if copy.is_some() {
            remove_unneeded_spool(spool_path).await?;
        }
        Ok(write)
    }

    async fn spool_guest(
        &self,
        key: &WorkspacePath,
        distribution: &WslPlace,
    ) -> Result<Option<SpooledFile>, ArtifactError> {
        let source = sidekicks_workspace::managed::open_reported_file(
            &self.spawner,
            distribution,
            key.0.name,
            key.1.as_str(),
        )
        .await?;
        match source {
            Some(source) => self.spool(source).await.map(Some),
            None => Ok(None),
        }
    }

    async fn spool_report(
        &self,
        key: &WorkspacePath,
    ) -> Result<Option<SpooledFile>, ArtifactError> {
        if let Some(distribution) = distribution_place(key.0.place.as_ref()) {
            return self.spool_guest(key, distribution).await;
        }
        let root = key.0.root.clone();
        let relative = PathBuf::from(key.1.as_str());
        let opened =
            tokio::task::spawn_blocking(move || ManagedFile::open(&root, &relative)).await??;
        match opened {
            Some(file) => self.spool(file).await.map(Some),
            None => Ok(None),
        }
    }

    // Writes `write` as `key`'s next version on `session_id`, unless its bytes equal the newest
    // one's, it is a folder already kept, or its file is gone.
    async fn record_version(
        &self,
        key: &WorkspacePath,
        session_id: SessionId,
        write: PathWrite,
    ) -> Result<(), ArtifactError> {
        let newest = match self.read_newest_version(key).await {
            Ok(version) => version,
            Err(error) => {
                return Err(match write {
                    PathWrite::Spooled(file) => remove_spool(file.payload.spool_path, error).await,
                    _ => error,
                });
            }
        };
        let (spooled, media_type) = match write {
            PathWrite::OnDisk(ManagedWorkspaceWriteKind::Folder) => {
                if matches!(newest, Some((_, ManagedWorkspaceWriteKind::Folder)))
                    || !is_reported_folder(
                        &self.spawner,
                        distribution_place(key.0.place.as_ref()),
                        key.0.name,
                        &key.0.root,
                        key.1.as_str(),
                    )
                    .await?
                {
                    return Ok(());
                }
                let spooled = self.spool(&[][..]).await?;
                (spooled, Some(FOLDER_MEDIA_TYPE))
            }
            PathWrite::Spooled(file) => (*file, None),
            PathWrite::OnDisk(ManagedWorkspaceWriteKind::File) => {
                let Some(spooled) = self.spool_report(key).await? else {
                    return Ok(());
                };
                (spooled, None)
            }
            PathWrite::ToolResult(reader) => (self.spool(reader).await?, None),
        };
        if media_type.is_none()
            && matches!(newest, Some((hash, ManagedWorkspaceWriteKind::File))
                if hash == spooled.content_hash)
        {
            return remove_unneeded_spool(spooled.payload.spool_path).await;
        }
        let spool_path = spooled.payload.spool_path.clone();
        let manifest = PublishedManifest {
            artifact_id: mint_artifact_id(),
            session_id,
            run_id: None,
            created_by: None,
            client_idempotency_key: None,
            artifact_type: ArtifactType::File,
            content_hash: spooled.content_hash,
            size_bytes: spooled.size_bytes,
            media_type: media_type.map_or_else(|| spooled.payload.media_type(), str::to_owned),
            natural_size: None,
            preview: None,
            metadata: file_name_metadata(key.1.as_str()),
            workspace_path: Some(ChatFolderPath {
                repo_mount_id: key.0.repo_mount_id,
                path: key.1.clone(),
            }),
            plan_id: None,
            created_at: manifest_created_at(self.clock.as_ref()),
        };
        let stored = self
            .pipeline
            .validate_and_store(&self.appender, spooled.payload, manifest, None, None)
            .await;
        match stored {
            Ok(_admitted) => {
                // The disk change can reach readers before the new version commits.
                if let Some(watch) = self.signals.folders.upgrade() {
                    watch.managed_change(key.0.name, key.0.place.as_ref());
                }
                Ok(())
            }
            Err(failure) => Err(remove_spool(spool_path, failure).await),
        }
    }

    // The digest and entry kind of `key`'s newest version, or none before its first.
    async fn read_newest_version(
        &self,
        key: &WorkspacePath,
    ) -> Result<Option<(ContentHash, ManagedWorkspaceWriteKind)>, ArtifactError> {
        let (folder, path) = key.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(NEWEST_VERSION_SQL)?
                    .query_row(
                        named_params! {
                            "@repoMountId": folder.repo_mount_id.text().as_str(),
                            "@workspacePath": path.as_str(),
                        },
                        |row| {
                            let hash = text_column(row, 0, ContentHash::from_stored)?;
                            let kind = if row.get::<_, String>(1)? == FOLDER_MEDIA_TYPE {
                                ManagedWorkspaceWriteKind::Folder
                            } else {
                                ManagedWorkspaceWriteKind::File
                            };
                            Ok((hash, kind))
                        },
                    )
                    .optional()?)
            })
            .await
    }

    // Copies `source` into a new spool file on the blocking pool, counting what the pipeline reads
    // of it as it goes; a copy that fails deletes what it began.
    async fn spool(
        &self,
        source: impl Read + Send + 'static,
    ) -> Result<SpooledFile, ArtifactError> {
        let spool_path = new_spool_path(self.pipeline.admission.spool_folder());
        let written_path = spool_path.clone();
        let copied =
            tokio::task::spawn_blocking(move || copy_into_spool(source, &written_path)).await;
        match copied {
            Ok(Ok(spooled)) => Ok(spooled.at(spool_path)),
            Ok(Err(failure)) => Err(remove_spool(spool_path, failure.into()).await),
            Err(interrupted) => Err(remove_spool(spool_path, interrupted.into()).await),
        }
    }

    // The chat a write only the watch reports is recorded on: the folder's earliest live holder,
    // as the folder's origin names it.
    async fn earliest_live_holder(
        &self,
        folder: &ChatFolder,
    ) -> Result<SessionId, ChatFileVersionError> {
        match self.folder_usage.read_origin(&folder.repo_mount_id).await? {
            RepoMountOrigin::Managed { session_id, .. } => Ok(session_id),
            RepoMountOrigin::Attached { .. } | RepoMountOrigin::Worktree { .. } => {
                unreachable!("a mount a chat folder's name finds is a managed mount")
            }
        }
    }

    fn lock_held_writes(&self) -> MutexGuard<'_, HeldWrites> {
        lock(&self.held_writes)
    }
}

impl FileToolWritePort for ChatFileVersions {
    fn open_file_tool_write(
        &self,
        opened: FileToolWriteOpened,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.open_call(opened)
                .await
                .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>)
        }
        .boxed()
    }

    fn settle_file_tool_write(
        &self,
        settled: FileToolWriteSettled,
        hold: Option<ClaimHold>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.settle_call(settled, hold)
                .await
                .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>)
        }
        .boxed()
    }
}

impl ResolvedClaim {
    // Reconstruct before reading any working bytes. Patches outside the driver's
    // budget or without a matching UTF-8 base have no claim to check.
    fn text(self, payloads: &PayloadStore) -> io::Result<Option<String>> {
        let text = match self {
            Self::Text(text) => text,
            Self::Patch {
                base_hash,
                unified_diff,
                reconstruction_bytes,
            } => {
                let source = payloads.open(&base_hash, None)?;
                // Only a claim needs reconstruction. Outside the driver's budget the watch
                // still streams the complete file, just as for an unreadable tool result.
                let Ok(size) = usize::try_from(source.metadata()?.len()) else {
                    return Ok(None);
                };
                // Budget the input, parsed names, growing output and encoding conversion.
                // A patched byte comes from either the base or the patch. Leave space for
                // UTF-16 with CRLF even when every input byte is a newline.
                let strings = size.saturating_add(unified_diff.len()).saturating_mul(6);
                if strings > reconstruction_bytes {
                    return Ok(None);
                }
                let mut bytes = Vec::with_capacity(size);
                copy_checked(source, &base_hash, size as u64, &mut bytes, || false)?;
                let Ok(base) = String::from_utf8(bytes) else {
                    return Ok(None);
                };
                // The base image can grow by every line in the patch. Count old and new
                // image storage while growing, splice scratch and the patch's own vectors
                // (a small vector may start with four entries even for one line).
                let patch_lines = unified_diff.lines().count();
                let hunks = unified_diff
                    .lines()
                    .filter(|line| line.starts_with("@@ "))
                    .count();
                let image = base.lines().count().saturating_add(patch_lines);
                let lines = image
                    .saturating_mul(3)
                    .saturating_add(patch_lines.saturating_mul(8));
                let storage = lines
                    .saturating_mul(size_of::<diffy::Line<'_, str>>())
                    .saturating_add(hunks.saturating_mul(4 * size_of::<diffy::Hunk<'_, str>>()));
                if storage > reconstruction_bytes - strings {
                    return Ok(None);
                }
                // A diff that does not parse or apply claims nothing to check the disk against.
                let Some(patched) = diffy::Patch::from_str(&unified_diff)
                    .ok()
                    .and_then(|patch| diffy::apply(&base, &patch).ok())
                else {
                    return Ok(None);
                };
                if patched.contains("\r\n") {
                    patched.replace("\r\n", "\n")
                } else {
                    patched
                }
            }
        };
        Ok(Some(text))
    }
}

impl SpoolCopy {
    fn at(self, spool_path: PathBuf) -> SpooledFile {
        SpooledFile {
            payload: SpooledPayload {
                spool_path,
                format: detect_media_type(&self.leading_bytes),
                is_utf8: self.is_utf8,
                declared_media_type: None,
            },
            content_hash: self.content_hash,
            size_bytes: self.size_bytes,
        }
    }
}

// The spool supplied this name. Losing its bytes is a storage error.
fn open_guest_spool(path: &Path) -> io::Result<ManagedFile> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    ManagedFile::open(folder, Path::new(name))?.ok_or_else(|| io::ErrorKind::NotFound.into())
}

// Copies `source` into a new private file at `spool_path`, hashing it, keeping its leading bytes
// and checking it is UTF-8 as each chunk lands.
fn copy_into_spool(mut source: impl Read, spool_path: &Path) -> io::Result<SpoolCopy> {
    sidekicks_platforms::create_private_folder(
        spool_path
            .parent()
            .expect("a spool file sits in the spool folder"),
    )?;
    let mut spool = sidekicks_platforms::create_new_file(spool_path, SPOOL_FILE_MODE)?;
    let mut utf8 = Utf8Check::default();
    let mut leading_bytes = Vec::new();
    let mut size_bytes: u64 = 0;
    let digest = copy_with_sha256(&mut source, &mut spool, |chunk| {
        utf8.feed(chunk);
        keep_leading_bytes(&mut leading_bytes, chunk);
        size_bytes += u64::try_from(chunk.len()).expect("a chunk's length fits a u64");
    })?;
    spool.sync_all()?;
    Ok(SpoolCopy {
        content_hash: ContentHash::of_sha256(&digest),
        leading_bytes,
        is_utf8: utf8.is_utf8(),
        size_bytes: SafeInt::new(size_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, "a file past 2^53 bytes"))?,
    })
}

// Discard a mismatching tool copy or a duplicate of the newest version.
async fn remove_unneeded_spool(spool_path: PathBuf) -> Result<(), ArtifactError> {
    Ok(tokio::task::spawn_blocking(move || std::fs::remove_file(spool_path)).await??)
}

#[cfg(test)]
mod tests;
