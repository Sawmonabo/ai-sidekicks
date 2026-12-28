//! Map a single readable prefix to the new checkout. Commands remain
//! historical. Their tool results never authorize automatic recovery here.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_workspace::git::turn_snapshot::refs::RunSnapshotPoint;
use sidekicks_workspace::git::turn_snapshot::service::fork::ForkBatch;
use sidekicks_workspace::git::worktree::creation::fork::ForkWorktree;
use sidekicks_workspace::trust_envelope::checkout_path;
use sidekicks_workspace::working_folder::SessionWorkingFolder;

use super::super::after_images::{AfterImage, RecordedImage};
use super::super::put_back::PutBackError;
use super::super::shadows::recorded_path;
use super::super::store::files::restore_source;
use super::super::store::{CommandWindowId, stored_version_of};
use super::ForkPoint;
use super::originals::Originals;
use crate::run::checkout::RunCheckout;

/// Keep each capture request small regardless of the number of turns in the prefix.
const CAPTURES_PER_BATCH: usize = 128;

/// SQL and disk work selected in one read of the parent.
#[derive(Default)]
pub(super) struct Saved {
    /// The original files for every saved write.
    pub(super) originals: Originals,
    /// The writes to include in the fork transaction.
    pub(super) statements: Vec<WriteStatement>,
    /// Private Git objects and ref bindings to publish first.
    pub(super) captures: Vec<ForkBatch>,
}

impl Saved {
    fn batch(&mut self) -> &mut ForkBatch {
        if self
            .captures
            .last()
            .is_none_or(|last| last.turns.len() + last.commands.len() >= CAPTURES_PER_BATCH)
        {
            self.captures.push(ForkBatch {
                start: self.captures.is_empty(),
                ..Default::default()
            });
        }
        self.captures.last_mut().expect("a capture batch")
    }
}

// Read all writes in recording order, including repeated writes to the
// same path. The chain check during undo depends on every intermediate result.
const VERSIONS: &str = "SELECT checkpoint_id, sequence, path, leg, kind, copy_hash,
        not_kept_reason, parent_real_path, window_id, shadow_id, permissions,
        tool_call_id, line_count, after_image, move_origin IS NOT NULL
    FROM checkpoint_versions WHERE checkpoint_id IN (SELECT value FROM json_each(?1))
    ORDER BY rowid";

/// Read kept windows and version chains, preserving their recording order.
pub(super) fn read(
    reader: &Connection,
    working: &SessionWorkingFolder,
    parent: &RunCheckout,
    target: &RunCheckout,
    owner: SessionId,
    points: Vec<ForkPoint>,
) -> Result<Saved, PutBackError> {
    let mut saved = Saved::default();
    let mut turns = HashSet::new();
    let mut copies = HashMap::new();
    let mut windows = HashMap::new();
    let repo = working
        .repository
        .as_ref()
        .ok_or(PutBackError::NoCheckout)?;
    saved.statements.push(WriteStatement {
        sql: "SELECT 1 FROM workspaces
               WHERE id = @workspace AND session_id = @session
                 AND repo_mount_id = @mount AND updated_at = @revision"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", owner.text().as_str()),
            text_binding("@workspace", repo.workspace_id.text().as_str()),
            text_binding("@mount", repo.repo_mount_id.text().as_str()),
            text_binding("@revision", repo.workspace_updated_at.as_str()),
        ]),
        expected_row_count: Some(1),
    });
    let mut commands = reader.prepare(
        "SELECT window_id, commit_before, head_before, commit_after, head_after,
                ignored_folders, git_common_dir, repo_mount_id, apart_run_id, ended_at
           FROM checkpoint_commands WHERE checkpoint_id = ? ORDER BY rowid",
    )?;
    for point in points {
        let old = &point.original;
        let copy = &point.copy;
        if old.session_id != owner || old.is_bring_back() {
            return Err(PutBackError::NoCheckout);
        }
        if turns.insert((old.run_id, old.turn_number)) {
            saved.batch().turns.push((
                RunSnapshotPoint::Turn {
                    run_id: old.run_id,
                    epoch: old.turn.epoch.0.get(),
                    ordinal: old.turn.position.0.get(),
                },
                copy.run_id,
            ));
        }
        saved.statements.push(WriteStatement {
            sql: "INSERT INTO checkpoint_uncaptured_turns
                (run_id, turn_number, checkpoint_id, cause, failed_step, left_in, ended_at)
                SELECT @run, turn_number, @copy, cause, failed_step, left_in, ended_at
                  FROM checkpoint_uncaptured_turns WHERE checkpoint_id = @original"
                .into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@run", copy.run_id.text().as_str()),
                text_binding("@copy", copy.checkpoint_id.as_str()),
                text_binding("@original", old.checkpoint_id.as_str()),
            ]),
            expected_row_count: None,
        });
        let mut rows = commands.query([old.checkpoint_id.as_str()])?;
        while let Some(row) = rows.next()? {
            let previous = text_column(row, 0, |id| CommandWindowId::parse(&id))?;
            let window = CommandWindowId::mint();
            let common = row.get::<_, Option<String>>(6)?;
            let from_checkout = common.as_deref().map(Path::new) == parent.source.common()
                && row.get::<_, Option<String>>(7)?.as_deref()
                    == Some(parent.repo_mount_id.text().as_str())
                && row.get::<_, Option<String>>(8)?.is_none();
            let ignored = if from_checkout {
                for (commit, head) in [(1, 2), (3, 4)] {
                    if let Some(commit) =
                        optional_text_column(row, commit, closed_word::<GitObjectId>)?
                    {
                        saved.batch().commands.push((
                            commit,
                            optional_text_column(row, head, closed_word::<GitObjectId>)?,
                        ));
                    }
                }
                let paths: Vec<FilesystemPath> = serde_json::from_str(&row.get::<_, String>(5)?)?;
                let rebased: Vec<_> = paths
                    .iter()
                    .filter_map(|path| relocated(parent, target, path).transpose())
                    .collect::<Result<_, _>>()?;
                Some(serde_json::to_string(&rebased)?)
            } else {
                None
            };
            windows.insert(previous, (window, from_checkout));
            saved.statements.push(WriteStatement {
                // No unfinished window, executing run, automatic comparison or parent clone link.
                sql: "INSERT INTO checkpoint_commands
                    (window_id, checkpoint_id, command, tool_call_id, started_at, ended_at,
                     covered, tree_before, head_before, commit_before, git_common_dir,
                     ignored_folders, repo_mount_id, tree_after, head_after, commit_after)
                    SELECT @new, @copy, command, tool_call_id, started_at, coalesce(ended_at, started_at),
                        covered IS 1 AND @ignored IS NOT NULL,
                        CASE WHEN @ignored IS NOT NULL THEN tree_before END,
                        head_before, CASE WHEN @ignored IS NOT NULL THEN commit_before END,
                        CASE WHEN @ignored IS NOT NULL THEN git_common_dir END, @ignored,
                        CASE WHEN @ignored IS NOT NULL THEN repo_mount_id END,
                        tree_after, head_after, CASE WHEN @ignored IS NOT NULL THEN commit_after END
                    FROM checkpoint_commands WHERE window_id = @old AND checkpoint_id = @point
                        AND ended_at IS @ended AND commit_before IS @before AND commit_after IS @after".into(),
                bindings: StatementBindings::Named(vec![
                    text_binding("@old", previous.text().as_str()),
                    text_binding("@new", window.text().as_str()),
                    text_binding("@point", old.checkpoint_id.as_str()),
                    text_binding("@copy", copy.checkpoint_id.as_str()),
                    nullable_text_binding("@ignored", ignored.as_deref()),
                    nullable_text_binding("@ended", row.get::<_, Option<String>>(9)?.as_deref()),
                    nullable_text_binding("@before", row.get::<_, Option<String>>(1)?.as_deref()),
                    nullable_text_binding("@after", row.get::<_, Option<String>>(3)?.as_deref()),
                ]),
                expected_row_count: Some(1),
            });
        }
        copies.insert(
            old.checkpoint_id.as_str().to_owned(),
            copy.checkpoint_id.clone(),
        );
    }
    let mut versions = reader.prepare(VERSIONS)?;
    let keys = serde_json::to_string(&copies.keys().collect::<Vec<_>>())?;
    let mut rows = versions.query([keys])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, bool>(14)? {
            return Err(PutBackError::NoCheckout);
        }
        let mut stored = stored_version_of(row)?;
        stored.checkpoint_id = copies[stored.checkpoint_id.as_str()].clone();
        let version = &mut stored.version;
        let original_folder = &version.parent_real_path;
        let place = parent.place.as_ref();
        let root = &parent.source.checkout_root;
        let destination = &target.source.checkout_root;
        let Some(name) = ForkWorktree::git_name(place, root, version.path.as_str()) else {
            // A separate checkout has no path in the new project tree.
            continue;
        };
        let directory = name.rsplit_once('/').map(|(folder, _)| folder);
        let containing = |root: &Path| match directory {
            Some(name) => {
                checkout_path(place, root, Path::new(name)).ok_or(PutBackError::NoCheckout)
            }
            None => Ok(root.to_owned()),
        };
        let mut eligible = original_folder.as_str() == containing(root)?.to_string_lossy();
        version.parent_real_path = recorded_path(&containing(destination)?)?;
        let new_path = recorded_path(
            &checkout_path(place, destination, Path::new(&name)).ok_or(PutBackError::NoCheckout)?,
        )?;
        let old_path = std::mem::replace(&mut version.path, new_path);
        if let Some(id) = &mut version.window_id {
            let (new_window, same_checkout) = windows.get(id).ok_or(PutBackError::NoCheckout)?;
            *id = *new_window;
            eligible &= *same_checkout;
        }
        let recorded =
            optional_text_column(row, 13, |text| serde_json::from_str::<RecordedImage>(&text))?;
        let result = if eligible
            && let Some(recorded) = recorded
            && let Some(admitted) = restore_source(reader, working, recorded.checkout, false)?
            && parent.source.accepts(&admitted.source, false)
        {
            // The original file identity of a large result is never the child's.
            let image = match recorded.image {
                AfterImage::Large { .. } => AfterImage::Unverified,
                image @ (AfterImage::Gone
                | AfterImage::Regular { .. }
                | AfterImage::RestoredPatch
                | AfterImage::Unverified) => image,
            };
            Some(RecordedImage::text(target, &image))
        } else {
            None
        };
        saved
            .originals
            .add(reader, owner, &old_path, stored, result)?;
    }
    Ok(saved)
}

fn relocated(
    source: &RunCheckout,
    target: &RunCheckout,
    path: &FilesystemPath,
) -> Result<Option<FilesystemPath>, PutBackError> {
    let place = source.place.as_ref();
    let Some(relative) = ForkWorktree::git_name(place, &source.source.checkout_root, path.as_str())
    else {
        return Ok(None);
    };
    let path = checkout_path(place, &target.source.checkout_root, Path::new(&relative))
        .ok_or(PutBackError::NoCheckout)?;
    Ok(Some(recorded_path(&path)?))
}
