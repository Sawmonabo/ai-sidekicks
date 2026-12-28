//! The state a write left behind. Undo compares it to the checkout before replacing or
//! removing each file, so a later editor's work survives even when the name stayed the same.

use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::cloud::CloudTaskCheckpointedPayload;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_platforms::{
    FileFacts, RegularFileOpen, file_facts_of, file_mode_of, open_regular_file,
};
use sidekicks_std::file::checked_file_digest;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_workspace::folder::canonical_path::folder_key;
use sidekicks_workspace::git::apply::{PatchChange, require_drained};
use sidekicks_workspace::git::is_checkout_path;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::capture::LARGE_FILE_BYTES;
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::trust_envelope::checkout_path;
use sidekicks_workspace::working_folder::read_working_folder;
use sidekicks_workspace::wsl::distribution_place;

use super::put_back::PutBackError;
use super::schema::{CheckpointVersionKind, CheckpointVersionLeg};
use super::store::CommandWindowId;
use super::store::shadows::ShadowId;
use crate::run::checkout::RunCheckout;

/// The write's own admission and result. Both belong to this particular version,
/// even if the same run subsequently admits another working folder.
#[derive(Serialize, Deserialize)]
pub(super) struct RecordedImage {
    pub(super) checkout: RunCheckout,
    pub(super) image: AfterImage,
}

impl RecordedImage {
    /// The single stored result for a command, file tool or patch.
    pub(super) fn text(checkout: &RunCheckout, image: &AfterImage) -> String {
        serde_json::to_string(&Self {
            checkout: checkout.clone(),
            image: image.clone(),
        })
        .expect("a recorded image contains only stored paths and file facts")
    }
}

/// Small files are checked by contents and mode. Large files keep the same bounded
/// evidence as the shadows used for their before-images.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum AfterImage {
    Gone,
    Regular {
        digest: String,
        mode: u32,
    },
    Large {
        facts: FileFacts,
        mode: u32,
        shadow: Option<ShadowId>,
    },
    /// A partial patch undo can count its original again if it still matches.
    /// This marker is never an expected image for a new replacement.
    RestoredPatch,
    Unverified,
}

impl AfterImage {
    /// Read from the first observation, preserving the same handle for a large-file clone.
    pub(super) fn observed(opened: &RegularFileOpen) -> io::Result<Self> {
        match opened {
            RegularFileOpen::Gone => Ok(Self::Gone),
            RegularFileOpen::Opened(file) => Self::of(file),
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => Ok(Self::Unverified),
        }
    }

    /// A confirmation for one path and version never covers another path or checkpoint.
    pub(super) fn comparison(
        &self,
        point: &SnapshotId,
        path: &FilesystemPath,
        sources: &[&RunCheckout],
    ) -> Sha256Hex {
        let bytes =
            serde_json::to_vec(&(point, path, sources, self)).expect("a file image is JSON");
        Sha256Hex::new(base16ct::lower::encode_string(&Sha256::digest(bytes)))
            .expect("a SHA-256 in lower-case hex matches its pattern")
    }

    /// Reads through the checked handle, rejecting changes during the read itself.
    pub(super) fn of(file: &File) -> io::Result<Self> {
        let facts = file_facts_of(file)?;
        let mode = file_mode_of(file)?;
        if facts.size > LARGE_FILE_BYTES {
            return Ok(Self::Large {
                facts,
                mode,
                shadow: None,
            });
        }
        Ok(match checked_file_digest(file, facts, mode)? {
            Some(digest) => Self::Regular { digest, mode },
            None => Self::Unverified,
        })
    }
}

/// An absent file is a result. An inaccessible file never authorizes a restore.
pub(super) fn read_path(root: &Path, path: &FilesystemPath) -> AfterImage {
    try_read_path(root, path).unwrap_or_else(|error| {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "could not check a file after writing it"
        );
        AfterImage::Unverified
    })
}

fn try_read_path(root: &Path, path: &FilesystemPath) -> io::Result<AfterImage> {
    let Ok(relative) = Path::new(path.as_str()).strip_prefix(root) else {
        return Ok(AfterImage::Unverified);
    };
    if !is_checkout_path(relative) {
        return Ok(AfterImage::Unverified);
    }
    AfterImage::observed(&open_regular_file(root, relative)?)
}

/// Takes one reading per path in the same place as the checkout.
pub(super) fn read_images(
    root: &Path,
    paths: impl IntoIterator<Item = FilesystemPath>,
) -> HashMap<FilesystemPath, AfterImage> {
    paths
        .into_iter()
        .map(|path| {
            let image = read_path(root, &path);
            (path, image)
        })
        .collect()
}

/// Read the edit batch on the machine that can verify its original checkout.
pub(super) async fn checked_images(
    git: &GitRunner,
    source: CheckoutSource,
    paths: Vec<FilesystemPath>,
) -> io::Result<HashMap<FilesystemPath, AfterImage>> {
    if source.is_unbound_git() {
        return Err(io::Error::other("Missing original checkout"));
    }
    let root = source.checkout_root.clone();
    source
        .read_checked(git, async {
            tokio::task::spawn_blocking(move || read_images(&root, paths))
                .await
                .map_err(io::Error::other)
        })
        .await
}

/// Attach a result to its own window or patch, never to an earlier edit of
/// the same name. Undo compares each result to the next write's original.
pub(super) fn record(
    point: &SnapshotId,
    path: &FilesystemPath,
    window: Option<CommandWindowId>,
    checkout: &RunCheckout,
    image: &AfterImage,
) -> WriteStatement {
    let leg = match window {
        Some(_) => CheckpointVersionLeg::Command,
        None => CheckpointVersionLeg::BringBack,
    };
    let value = RecordedImage::text(checkout, image);
    WriteStatement {
        sql: "UPDATE checkpoint_versions SET after_image = @image
              WHERE checkpoint_id = @point AND path = @path AND leg = @leg
                AND window_id IS @window AND after_image IS NULL"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@point", point.as_str()),
            text_binding("@path", path.as_str()),
            text_binding("@leg", leg.into()),
            nullable_text_binding(
                "@window",
                window
                    .as_ref()
                    .map(CommandWindowId::text)
                    .as_ref()
                    .map(UuidText::as_str),
            ),
            text_binding("@image", &value),
        ]),
        expected_row_count: Some(1),
    }
}

/// Persist the private merge's actual bytes and permissions with the original
/// version before publication. A concurrent save cannot become its result.
pub fn record_patch(
    point: &SnapshotId,
    checkout: &RunCheckout,
    change: &PatchChange,
) -> WriteStatement {
    let image = change
        .after
        .as_ref()
        .map_or(AfterImage::Gone, |file| AfterImage::Regular {
            digest: file.digest.clone(),
            mode: file.mode,
        });
    record(point, &change.path, None, checkout, &image)
}

/// One prepared read of a claim's versions during completion or recovery.
pub const PATCH_COMPLETION_STATEMENT_CAPACITY: usize = 1;

struct PlannedFile {
    path: FilesystemPath,
    sequence: i64,
    before: AfterImage,
    after: RecordedImage,
}

fn planned_files(
    reader: &rusqlite::Connection,
    session: SessionId,
    point: &SnapshotId,
) -> rusqlite::Result<Vec<PlannedFile>> {
    let mut query = reader.prepare_cached(
        "SELECT v.path, v.sequence, v.kind, v.copy_hash, v.permissions, v.after_image
           FROM checkpoint_versions v JOIN session_checkpoints c ON c.checkpoint_id=v.checkpoint_id
          WHERE c.session_id=? AND c.checkpoint_id=? AND v.leg=? AND v.window_id IS NULL
            AND v.move_origin IS NULL
            AND NOT EXISTS (
                 SELECT 1 FROM checkpoint_uncaptured_turns missing
                  WHERE missing.run_id=c.run_id AND missing.turn_number=c.turn_number
                    AND missing.left_in IS NOT NULL)
          ORDER BY v.sequence",
    )?;
    let leg: &'static str = CheckpointVersionLeg::BringBack.into();
    let rows = query.query_map([session.text().as_str(), point.as_str(), leg], |row| {
        let before = match text_column(row, 2, closed_word::<CheckpointVersionKind>)? {
            CheckpointVersionKind::Created => AfterImage::Gone,
            CheckpointVersionKind::Copy => AfterImage::Regular {
                digest: row.get(3)?,
                mode: row.get(4)?,
            },
            CheckpointVersionKind::Shadow | CheckpointVersionKind::NotKept => {
                return Err(rusqlite::Error::InvalidQuery);
            }
        };
        Ok(PlannedFile {
            path: text_column(row, 0, FilesystemPath::new)?,
            sequence: row.get(1)?,
            before,
            after: text_column(row, 5, |text| serde_json::from_str(&text))?,
        })
    })?;
    rows.collect()
}

/// A failed or cancelled checkpoint append, or a withdrawn version, can
/// leave copies unnamed. Report them to the normal sweep under the copy hold.
pub struct PendingPatchCopies(Option<SessionId>);

impl PendingPatchCopies {
    /// Start before keeping a copy or withdrawing its recorded name.
    pub fn new(session: SessionId) -> Self {
        Self(Some(session))
    }

    /// All kept copies are now named by durable versions.
    pub fn recorded(mut self) {
        self.0 = None;
    }
}

impl Drop for PendingPatchCopies {
    fn drop(&mut self) {
        if let Some(session) = self.0 {
            super::copies::mark_unnamed_keep_session(session);
        }
    }
}

/// A verified completion, or a conservative accounting after interruption.
pub struct PatchCompletion<'hold> {
    // The normal publisher already holds the checkout. Recovery must take
    // the very same key through the completion append.
    _recovery: Option<KeyHold<'hold, PathBuf>>,
    /// Remove only versions known to have made no change, in the completion append.
    pub statements: Vec<WriteStatement>,
    /// Every planned change is proven untouched, so the claim can be released.
    pub untouched: bool,
    /// Paths skipped before publication or unresolved on recovery.
    pub skipped: Vec<FilesystemPath>,
    /// Files with conflict markers written by the private merge.
    pub conflicts: Vec<FilesystemPath>,
}

/// Resolve an exclusive bring-back claim. A lost acknowledgement needs checkout
/// comparisons, never a second application. Ambiguous files stay protected.
/// Fails on an incomplete claim or inconsistent checkpoint rows.
pub async fn complete_patch<'hold>(
    checkout_lock: &'hold KeyedLock<PathBuf>,
    reads: &DatabaseReadPool,
    git: &GitRunner,
    work: &OwnerFolderWork,
    claim: &CloudTaskCheckpointedPayload,
    missed: Option<BTreeSet<FilesystemPath>>,
) -> Result<PatchCompletion<'hold>, PutBackError> {
    let point = claim.snapshot_id.clone();
    let session = claim.task.session_id;
    let (recovery, selected) = if missed.is_none() {
        let folder = reads
            .read(ReadLength::Short, move |db| {
                read_working_folder(db, &session).map_err(PutBackError::from)
            })
            .await?;
        let repo = folder.repository.as_ref().ok_or(PutBackError::NoCheckout)?;
        let key = folder_key(git, folder.place.as_ref(), repo.checkout()).await?;
        (Some(checkout_lock.acquire(key).await), Some(folder))
    } else {
        (None, None)
    };
    let (files, live) = reads
        .read(ReadLength::Long, move |db| {
            let snapshot = db.unchecked_transaction()?;
            let files = planned_files(&snapshot, session, &point)?;
            let captured = &files
                .first()
                .ok_or(PutBackError::MissingPatch)?
                .after
                .checkout;
            let live = if let Some(selected) = selected {
                if read_working_folder(&snapshot, &session)? != selected {
                    return Err(PutBackError::NoCheckout);
                }
                super::store::files::restore_source(&snapshot, &selected, captured.clone(), false)?
                    .ok_or(PutBackError::NoCheckout)?
            } else {
                captured.clone()
            };
            Ok::<_, PutBackError>((files, live))
        })
        .await?;
    // A verified move changes version paths but retains the original
    // checkout evidence inside every recorded after-image.
    let checkout = &files[0].after.checkout;
    if files.len() != claim.planned_paths.len()
        || files
            .iter()
            .zip(&claim.planned_paths)
            .enumerate()
            .any(|(index, (file, name))| {
                let path = checkout_path(
                    live.place.as_ref(),
                    &live.source.checkout_root,
                    Path::new(name.as_str()),
                );
                usize::try_from(file.sequence).ok() != Some(index)
                    || &file.after.checkout != checkout
                    || path.as_deref().and_then(Path::to_str) != Some(file.path.as_str())
            })
    {
        return Err(io::Error::from(io::ErrorKind::InvalidData).into());
    }
    let current = if recovery.is_some() {
        require_drained(git, live.place.as_ref(), &live.source, work).await?;
        let paths = files.iter().map(|file| file.path.clone()).collect();
        read_checkout_images(git, &live, paths).await?
    } else {
        HashMap::new()
    };
    let mut statements = Vec::new();
    let mut skipped = claim.skipped_paths.iter().cloned().collect::<BTreeSet<_>>();
    let mut conflicts = claim
        .conflicting_paths
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    for (name, file) in claim.planned_paths.iter().zip(files) {
        let untouched = if let Some(missed) = &missed {
            if !missed.contains(name) {
                continue;
            }
            true
        } else {
            let image = current.get(&file.path);
            if image == Some(&file.after.image) {
                continue;
            }
            image == Some(&file.before)
        };
        skipped.insert(name.clone());
        conflicts.remove(name);
        if untouched {
            statements.push(WriteStatement {
                sql: "DELETE FROM checkpoint_versions
                      WHERE checkpoint_id = @point AND sequence = @sequence
                        AND path = @path AND leg = @leg
                        AND window_id IS NULL AND after_image = @image AND move_origin IS NULL"
                    .into(),
                bindings: StatementBindings::Named(vec![
                    text_binding("@point", claim.snapshot_id.as_str()),
                    ("@sequence".into(), file.sequence.into()),
                    text_binding("@path", file.path.as_str()),
                    text_binding("@leg", CheckpointVersionLeg::BringBack.into()),
                    text_binding(
                        "@image",
                        &RecordedImage::text(&file.after.checkout, &file.after.image),
                    ),
                ]),
                expected_row_count: Some(1),
            });
        }
    }
    Ok(PatchCompletion {
        _recovery: recovery,
        untouched: statements.len() == claim.planned_paths.len(),
        statements,
        skipped: skipped.into_iter().collect(),
        conflicts: conflicts.into_iter().collect(),
    })
}

/// Reads the named files in the original checkout. Fails if the original binding
/// changes. A file tool caller confines its list to the execution folder.
pub(super) async fn read_checkout_images(
    git: &GitRunner,
    checkout: &RunCheckout,
    paths: Vec<FilesystemPath>,
) -> io::Result<HashMap<FilesystemPath, AfterImage>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    let source = checkout.source.clone();
    if let Some(distribution) = distribution_place(checkout.place.as_ref()) {
        tokio::time::timeout(
            sidekicks_platforms::wsl::CALL_DEADLINE,
            super::distribution::after_images(git, distribution, source, paths),
        )
        .await?
    } else {
        checked_images(git, source, paths).await
    }
}
