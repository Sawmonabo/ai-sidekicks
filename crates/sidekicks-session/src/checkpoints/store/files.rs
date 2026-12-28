//! The metadata shared by an undo's dry run and the put-back, read on one snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreAlsoChanged, SessionRestoreUncoveredWork, SnapshotId,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::cloud::store::{
    ACTIVE_BRING_BACKS, PENDING_BRING_BACKS, can_undo_bring_back,
};
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_workspace::git::worktree::creation::fork::ForkWorktree;
use sidekicks_workspace::trust_envelope::is_contained_at;
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

use super::predecessor::Predecessor;
use super::shadows::{Shadow, ShadowId, VolumeFolder, read_shadow, volume_folders};
use super::uncovered::{UncoveredWork, uncovered_work};
use super::{
    Checkpoint, CheckpointBoundary, CheckpointVersion, CheckpointWrite, ReachedBindings,
    StoredCheckpointVersion, failed_edits,
};
use crate::checkpoints::after_images::{AfterImage, RecordedImage};
use crate::checkpoints::command_windows::CommandWindows;
use crate::checkpoints::put_back::PutBackError;
use crate::checkpoints::put_back::continuity::ShadowLink;
use crate::checkpoints::schema::{
    CheckpointVersionContent, CheckpointVersionKind, CheckpointVersionLeg, UncapturedTurnCause,
};
use crate::run::checkout::RunCheckout;
use crate::run::turn_capture::LastRunSettled;

static OPENING_WORDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(event.payload, '$.firstWords')
         FROM session_checkpoints AS point
         JOIN session_events AS event
           ON event.session_id = point.session_id AND event.sequence = point.message_sequence
         WHERE point.run_id = @run AND point.turn_number <= @turn AND event.type = '{}'
           AND {} AND point.position = (SELECT min(position) FROM session_checkpoints
                WHERE run_id = point.run_id AND turn_number = point.turn_number)
         ORDER BY point.turn_number DESC LIMIT 1",
        SessionEventType::UserMessageSent.as_str(),
        readable_event_sql("event")
    )
});

fn opening_words(
    reader: &Connection,
    run_id: RunId,
    turn_number: SafeInt<1>,
    bound: i64,
) -> rusqlite::Result<String> {
    Ok(reader
        .prepare_cached(&OPENING_WORDS)?
        .query_row(
            named_params! {
                "@run": run_id.text().as_str(),
                "@turn": i64::from(turn_number),
                "@read_bound": bound,
            },
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| format!("Turn {}", i64::from(turn_number))))
}

const WINDOWS: &str = concat!(
    "SELECT commands.ignored_folders, commands.covered IS NOT 1
     FROM checkpoint_commands AS commands
     JOIN session_checkpoints AS checkpoints
           ON checkpoints.checkpoint_id = commands.checkpoint_id
     WHERE ",
    available_checkpoints!(),
    " AND ",
    selected_commands!()
);

// A branch change wins even where another window or edit recorded the earliest version.
const BRANCH_MOVED: &str = concat!(
    "SELECT DISTINCT versions.path
     FROM checkpoint_commands AS commands
     JOIN session_checkpoints AS checkpoints
           ON checkpoints.checkpoint_id = commands.checkpoint_id
     JOIN checkpoint_versions AS versions ON versions.window_id = commands.window_id
        AND versions.checkpoint_id = commands.checkpoint_id
     WHERE commands.tree_after IS NOT NULL AND commands.head_before IS NOT commands.head_after
        AND ",
    available_checkpoints!(),
    " AND ",
    selected_commands!()
);

const HEAD_MOVES: &str = concat!(
    "SELECT DISTINCT commands.head_before, commands.head_after
     FROM checkpoint_commands AS commands
     JOIN session_checkpoints AS checkpoints
           ON checkpoints.checkpoint_id = commands.checkpoint_id
     WHERE commands.tree_after IS NOT NULL AND commands.head_before IS NOT commands.head_after
        AND ",
    available_checkpoints!(),
    " AND ",
    selected_commands!()
);

/// Protect unsettled moves, patches and other sessions' file publications.
/// A stage can already have replaced the file. A verified replacement still
/// owns it until the receipt retires the old versions. Match the frozen place
/// and pair each version with its progress by the original plan index.
pub(in crate::checkpoints) static PENDING_PATHS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH moving AS (
            SELECT v.path, v.move_origin ->> '$.path' AS original
              FROM checkpoint_versions AS v
              JOIN session_checkpoints AS c ON c.checkpoint_id = v.checkpoint_id
              JOIN sessions AS owner ON owner.id = c.session_id
             WHERE v.move_origin IS NOT NULL
               AND owner.place IS (SELECT place FROM sessions WHERE id = @sessionId)
        ), restoring AS (
            SELECT rowid AS grant_id, files_plan
              FROM session_restores
             WHERE session_id <> @sessionId AND accepted IS NOT NULL
               AND outcome IS NULL AND files_plan IS NOT NULL
               AND (files_plan ->> '$.plan.place') IS
                   (SELECT place ->> '$' FROM sessions WHERE id = @sessionId)
        )
        SELECT path FROM moving UNION SELECT original FROM moving
        UNION SELECT saved.value ->> '$.version.path'
          FROM restoring, json_each(files_plan, '$.plan.versions') AS saved
         WHERE (grant_id, saved.key) IN (
            SELECT grant_id, state.key
              FROM restoring, json_each(files_plan, '$.batch.paths') AS state
             WHERE json_type(state.value, '$.Pending[1]') = 'object'
                OR json_type(state.value, '$.Restored') = 'object')
        UNION SELECT pending_versions.path
        FROM ({PENDING_BRING_BACKS}) AS claim
        JOIN sessions AS owner ON owner.id = claim.session_id
        JOIN checkpoint_versions AS pending_versions
          ON pending_versions.checkpoint_id = claim.snapshot_id
        WHERE owner.place IS (SELECT place FROM sessions WHERE id = @sessionId)"
    )
});

/// Writes still in effect, including patches that have only partly been undone.
pub(in crate::checkpoints) static ACTIVE_WRITE: LazyLock<String> = LazyLock::new(|| {
    let patch = <&str>::from(CheckpointVersionLeg::BringBack);
    format!(
        "changes.move_origin IS NULL AND (changes.leg <> '{patch}' OR EXISTS (
           SELECT 1 FROM ({ACTIVE_BRING_BACKS}) AS active
            WHERE active.session_id = other.session_id
              AND active.snapshot_id = other.checkpoint_id))"
    )
});

// Combine the checkpoint's own writes with later changes in the same place. Keep the
// original image from versions_after, but protect the last result of each path.
// A command captures a whole checkout. If another command ran there at the same
// time, even an apparent after-image cannot prove which run changed the path.
// Same-session writes outside the selection can block Undo but never grant
// consent or enter its receipt. Helpers also guard the open command window.
// For a patch or turn, only a write after this path's first selected row counts.
static WRITES: LazyLock<String> = LazyLock::new(|| {
    let available = selected_versions!();
    let pending = PENDING_PATHS.as_str();
    let active = ACTIVE_WRITE.as_str();
    format!(
        "WITH pending AS ({pending}), own AS (
        SELECT versions.path,
               CASE WHEN pending.path IS NULL AND (@helperCalls IS NULL
                    OR capture.window_id IS NULL
                    OR (capture.covered IS 1 AND NOT EXISTS (
                         SELECT 1 FROM checkpoint_commands AS concurrent
                           JOIN session_checkpoints AS owner
                             ON owner.checkpoint_id = concurrent.checkpoint_id
                          WHERE owner.session_id = @sessionId
                            AND concurrent.window_id <> capture.window_id
                            AND concurrent.apart_run_id IS capture.apart_run_id
                            AND concurrent.started_at <= capture.ended_at
                            AND (concurrent.ended_at IS NULL
                                 OR concurrent.ended_at >= capture.started_at))))
                    THEN versions.after_image END AS after_image,
               versions.rowid AS written,
               COALESCE(capture.started_at, versions.recorded_at) AS started,
               versions.kind, versions.copy_hash, versions.permissions, versions.shadow_id,
               versions.leg, versions.checkpoint_id, versions.sequence, versions.recorded_at,
               versions.window_id, versions.tool_call_id, versions.executing_run_id
        FROM session_checkpoints AS checkpoints
        JOIN checkpoint_versions AS versions ON versions.checkpoint_id = checkpoints.checkpoint_id
        LEFT JOIN checkpoint_commands AS capture ON capture.window_id = versions.window_id
        LEFT JOIN pending ON pending.path = versions.path
        WHERE {available})
    SELECT NULL AS session_id, path, after_image, written, kind, copy_hash, permissions,
           shadow_id, leg, checkpoint_id, sequence, recorded_at, window_id, tool_call_id,
           executing_run_id
    FROM own
    UNION ALL
    SELECT CASE WHEN other.session_id <> @sessionId THEN other.session_id END,
           changes.path, CASE WHEN other.session_id <> @sessionId THEN changes.after_image END,
           changes.rowid AS written,
           changes.kind, changes.copy_hash, changes.permissions, changes.shadow_id,
           changes.leg, CASE WHEN other.session_id <> @sessionId THEN changes.checkpoint_id END,
           changes.sequence, changes.recorded_at, changes.window_id, changes.tool_call_id,
           changes.executing_run_id
     FROM (SELECT path, min(written) AS first_write, min(started) AS started
             FROM own GROUP BY path) AS paths
     JOIN checkpoint_versions AS changes ON changes.path = paths.path
     JOIN session_checkpoints AS other ON other.checkpoint_id = changes.checkpoint_id
     JOIN sessions AS other_session ON other_session.id = other.session_id
     WHERE @onlyTurn IS NULL
       AND changes.rowid NOT IN (SELECT written FROM own)
       AND {active}
       AND other_session.place IS (SELECT place FROM sessions WHERE id = @sessionId)
       AND CASE WHEN @helperCalls IS NOT NULL THEN changes.recorded_at >= paths.started
                WHEN other.session_id = @sessionId THEN changes.rowid > paths.first_write
                ELSE changes.recorded_at >= (SELECT created_at FROM session_checkpoints
                      WHERE session_id = @sessionId AND run_id = @runId
                        AND epoch = @epoch AND position = @position LIMIT 1) END
    ORDER BY written"
    )
});

impl Checkpoint {
    /// A turn comparison captures the live checkout under its own lock.
    pub(in crate::checkpoints) fn compares_live_files(&self) -> bool {
        matches!(
            self.boundary,
            CheckpointBoundary::AfterTurn { .. } | CheckpointBoundary::Start
        )
    }
}

/// A blocking image writer may outlive the request waiting on it.
pub(in crate::checkpoints) type CopyHold = Arc<KeyReadHold<'static, SessionId>>;

/// One reading held from before fork creation through the final live checkout checks.
pub struct HeldFilePlan {
    /// The requested point, including the session that owns the copies.
    pub(in crate::checkpoints) point: Checkpoint,
    /// Keep an unavailable plan as a file outcome on an otherwise successful fork.
    pub(in crate::checkpoints) plan: Result<FilePlan, PutBackError>,
    /// Sweeps cannot reclaim an image before the fork has consumed it.
    pub(in crate::checkpoints) _copies: CopyHold,
}

impl HeldFilePlan {
    /// The file names Git can check before running a fork's checkout hooks.
    pub(crate) fn fork_paths(&self) -> Vec<String> {
        let Ok(plan) = &self.plan else {
            return Vec::new();
        };
        let Some(root) = &plan.checkout_root else {
            return Vec::new();
        };
        plan.fork_candidates()
            .filter_map(|path| ForkWorktree::git_name(plan.place.as_ref(), root, path.as_str()))
            .collect()
    }
}

/// A file restore's before-images and the windows and other sessions that can rule them out.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::checkpoints) struct FilePlan {
    /// The place where the checked paths have meaning.
    pub(in crate::checkpoints) place: Option<sidekicks_contracts::place::Place>,
    /// The session that owns the images.
    pub(in crate::checkpoints) session_id: SessionId,
    /// The working folder to resolve the recorded absolute paths against.
    pub(in crate::checkpoints) checkout: Option<PathBuf>,
    /// The checkout above a working subfolder. A fork relocates paths from this root.
    pub(in crate::checkpoints) checkout_root: Option<PathBuf>,
    /// The attached mount selected for this plan, including for a pending fork.
    pub(in crate::checkpoints) mount: Option<RepoMountId>,
    /// One admission per distinct source, shared across the restore and guest transport.
    pub(in crate::checkpoints) sources: Vec<RunCheckout>,
    /// Every source that contributed to a continuous chain of writes for each file.
    pub(in crate::checkpoints) origins: HashMap<FilesystemPath, Vec<usize>>,
    /// One earliest version per path, in path order.
    pub(in crate::checkpoints) versions: Vec<StoredCheckpointVersion>,
    /// Some files at the selected message could not be verified.
    pub(in crate::checkpoints) incomplete_anchor: bool,
    /// A fork must check this creation mode before counting omitted files as unchanged.
    pub(in crate::checkpoints) omitted_mode: Option<u32>,
    /// Only a fork can authorize these saved paths against a new worktree.
    pub(in crate::checkpoints) anchor_paths: HashSet<FilesystemPath>,
    /// The last state recorded for each path. Missing evidence never authorizes a write.
    pub(in crate::checkpoints) after_images: HashMap<FilesystemPath, AfterImage>,
    /// Large files, including those superseded at a later capture.
    pub(in crate::checkpoints) shadows: HashMap<ShadowId, Result<Shadow, String>>,
    /// Ordered pairs of independent clones that must agree on disk before restore.
    pub(in crate::checkpoints) links: HashMap<FilesystemPath, Vec<ShadowLink<ShadowId>>>,
    /// The folders this session owns on other volumes.
    pub(in crate::checkpoints) volumes: Vec<VolumeFolder>,
    /// Whether this checkout has a real Git index.
    pub(in crate::checkpoints) is_git: bool,
    /// A partial cloud undo can be retried after one or more files succeeded.
    pub(in crate::checkpoints) bring_back: bool,
    /// Branch changes that may have committed earlier writes without touching their contents.
    pub(in crate::checkpoints) head_moves: Vec<(Option<GitObjectId>, Option<GitObjectId>)>,
    /// Unresolved merges in the index, read only at apply time.
    pub(in crate::checkpoints) unmerged: HashSet<FilesystemPath>,
    /// Paths touched while a command moved the branch.
    pub(in crate::checkpoints) branch_moved: HashSet<FilesystemPath>,
    /// Other sessions that recorded each path since this point.
    pub(in crate::checkpoints) also_changed_by: Vec<SessionRestoreAlsoChanged>,
    /// Whether the preview includes a command window.
    pub(in crate::checkpoints) commands_ran_after_point: bool,
    /// Folders the command windows left out, in path order.
    pub(in crate::checkpoints) ignored_folders: Vec<FilesystemPath>,
    /// Work without a complete capture, for the preview.
    pub(in crate::checkpoints) uncovered: Vec<SessionRestoreUncoveredWork>,
}

impl FilePlan {
    /// A retry may lose permission to write a path but cannot gain any. Keep
    /// the accepted source order, including intervening writers of the same file.
    pub(in crate::checkpoints) fn limit_to_frozen_writes(&mut self, fresh: Self) {
        let later = fresh
            .versions
            .iter()
            .map(|stored| (&stored.version.path, stored))
            .collect::<HashMap<_, _>>();
        for stored in &self.versions {
            let path = &stored.version.path;
            let same_origins = self
                .origins
                .get(path)
                .zip(fresh.origins.get(path))
                .is_some_and(|(first, now)| {
                    first.len() == now.len()
                        && first.iter().zip(now).all(|(before, after)| {
                            self.sources
                                .get(*before)
                                .is_some_and(|source| Some(source) == fresh.sources.get(*after))
                        })
                });
            if later.get(path).copied() != Some(stored)
                || fresh.links.get(path) != self.links.get(path)
                || fresh.after_images.get(path) != self.after_images.get(path)
                || !same_origins
            {
                self.after_images
                    .insert(path.clone(), AfterImage::Unverified);
            }
        }
        self.branch_moved.extend(fresh.branch_moved);
        self.head_moves = fresh.head_moves;
        self.also_changed_by.extend(fresh.also_changed_by);
    }

    // A normal session uses its stored after-images. A recovery compares the live
    // folder, and another session may have written the same path again since preview.
    pub(in crate::checkpoints) fn comparisons<'plan>(
        &'plan self,
        point: &'plan Checkpoint,
    ) -> impl Iterator<Item = (&'plan FilesystemPath, Sha256Hex)> {
        let recovery = point.compares_live_files() || point.is_helper();
        let shared = self.excluded_paths();
        self.versions.iter().filter_map(move |stored| {
            let path = &stored.version.path;
            if !recovery && !shared.contains(path) {
                return None;
            }
            let image = self.after_images.get(path)?;
            let sources = self
                .origins
                .get(path)?
                .iter()
                .map(|index| self.sources.get(*index))
                .collect::<Option<Vec<_>>>()?;
            Some((path, image.comparison(&point.checkpoint_id, path, &sources)))
        })
    }

    /// A preview's consent covers only that comparison and those sessions' paths.
    pub(in crate::checkpoints) fn apply_consent(
        &mut self,
        point: &Checkpoint,
        compared_files: &[Sha256Hex],
        include_also_changed: &[SessionRestoreAlsoChanged],
    ) {
        let compared: HashSet<_> = compared_files.iter().collect();
        let stale: Vec<_> = self
            .comparisons(point)
            .filter(|(_, digest)| !compared.contains(digest))
            .map(|(path, _)| path.clone())
            .collect();
        for path in stale {
            self.after_images.insert(path, AfterImage::Unverified);
        }
        let approved: HashSet<_> = include_also_changed
            .iter()
            .flat_map(|other| other.paths.iter().map(|path| (other.session_id, path)))
            .collect();
        for other in &mut self.also_changed_by {
            other
                .paths
                .retain(|path| !approved.contains(&(other.session_id, path)));
        }
    }

    /// A previous attempt may already have restored a patch path. A new
    /// checkout may already match a normalized file from the saved turn.
    /// Neither case needs a rewrite when bytes and permissions match.
    pub(in crate::checkpoints) fn restored_lines(
        &self,
        version: &CheckpointVersion,
        current: &AfterImage,
        expected: Option<&AfterImage>,
        fork: bool,
    ) -> Option<u64> {
        match expected? {
            image if fork && image == current => {}
            AfterImage::Regular { .. } | AfterImage::Gone | AfterImage::RestoredPatch
                if !fork && self.bring_back && version.leg == CheckpointVersionLeg::BringBack => {}
            _ => return None,
        }
        match (&version.content, current) {
            (CheckpointVersionContent::Created, AfterImage::Gone) => Some(0),
            (
                CheckpointVersionContent::Copy {
                    hash,
                    mode,
                    line_count,
                },
                AfterImage::Regular { digest, mode: now },
            ) if hash.as_str() == digest && mode == now => Some(*line_count),
            _ => None,
        }
    }
}

/// Wait for the live captures first. A failed close must not disappear just because its
/// window stopped being open while Undo was waiting for Stop.
pub(in crate::checkpoints) fn capture_status(
    reader: &Connection,
    point: &Checkpoint,
) -> rusqlite::Result<(Option<super::CommandWindowId>, bool)> {
    let snapshot = reader.unchecked_transaction()?;
    let reader = &snapshot;
    let later = point.later_runs(reader)?;
    let bindings = ReachedBindings::new(point.session_id, point, &later);
    let mut statement = reader.prepare_cached(concat!(
        "SELECT commands.window_id FROM checkpoint_commands AS commands
         JOIN session_checkpoints AS checkpoints
           ON checkpoints.checkpoint_id = commands.checkpoint_id
         WHERE commands.ended_at IS NULL AND ",
        reached_checkpoints!(),
        " AND ",
        selected_commands!(),
        " ORDER BY commands.rowid LIMIT 1"
    ))?;
    let open = statement
        .query_row(bindings.params().as_slice(), |row| {
            text_column(row, 0, |text| super::CommandWindowId::parse(&text))
        })
        .optional()?;
    let complete = open.is_none()
        && !reader
            .prepare_cached(concat!(
                "SELECT 1 FROM checkpoint_commands AS commands
             JOIN session_checkpoints AS checkpoints
               ON checkpoints.checkpoint_id = commands.checkpoint_id
             WHERE commands.covered IS NOT 1 AND ",
                reached_checkpoints!(),
                " AND ",
                selected_commands!(),
            ))?
            .exists(bindings.params().as_slice())?
        && !reader
            .prepare_cached(&super::FAILED_EDITS_SQL)?
            .exists(bindings.params().as_slice())?;
    Ok((open, complete))
}

/// Special cases for reading stored versions. A fork can use only the
/// steers between the chosen message and the end of its captured turn.
pub(in crate::checkpoints) enum FileRead<'a> {
    Preview(LastRunSettled, i64, &'a CommandWindows),
    Steers,
}

/// Reads the same reach as the conversation, with coverage details only for a preview.
pub(in crate::checkpoints) fn read_file_plan(
    reader: &Connection,
    point: &Checkpoint,
    purpose: Option<FileRead<'_>>,
) -> Result<FilePlan, PutBackError> {
    let snapshot = reader.unchecked_transaction()?;
    let session_id = point.session_id;
    let folder = read_working_folder(&snapshot, &session_id)?;
    let is_git = folder
        .repository
        .as_ref()
        .is_some_and(|mount| mount.vcs_type == VcsType::Git);
    let checkout_root = folder
        .repository
        .as_ref()
        .map(|mount| mount.checkout().to_owned())
        .filter(|root| {
            folder
                .working_folder
                .as_ref()
                .is_some_and(|path| is_contained_at(folder.place.as_ref(), path, root))
        });
    let checkout = match (&checkout_root, point.is_bring_back()) {
        (Some(root), true) => Some(root.clone()),
        _ => folder.working_folder.clone(),
    };
    let steers = matches!(purpose, Some(FileRead::Steers));
    let later = if steers {
        Vec::new()
    } else {
        point.later_runs(&snapshot)?
    };
    let mut bindings = ReachedBindings::new(session_id, point, &later);
    if steers {
        bindings.only_turn = Some(i64::from(point.turn_number));
    }
    // Never authorize a partial restore while the same snapshot contains
    // versions that could still return to the old folder.
    if snapshot
        .prepare_cached(concat!(
            "SELECT 1 FROM session_checkpoints AS checkpoints
         JOIN checkpoint_versions AS versions ON versions.checkpoint_id = checkpoints.checkpoint_id
         WHERE versions.move_origin IS NOT NULL AND ",
            reached_checkpoints!(),
            " AND ",
            helper_versions!(),
            " LIMIT 1"
        ))?
        .exists(bindings.params().as_slice())?
    {
        return Err(PutBackError::Checkout(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "The project’s undo points are still moving.",
        )));
    }
    let mut versions = bindings.versions(&snapshot)?;
    if point.is_bring_back()
        && (versions.is_empty()
            || versions.iter().any(|stored| {
                stored.checkpoint_id != point.checkpoint_id
                    || stored.version.leg != CheckpointVersionLeg::BringBack
            })
            || !can_undo_bring_back(
                &snapshot,
                session_id,
                &point.checkpoint_id,
                Some(versions.len()),
            )?)
    {
        return Err(PutBackError::MissingPatch);
    }
    let branch_moved = snapshot
        .prepare_cached(BRANCH_MOVED)?
        .query_map(bindings.params().as_slice(), |row| {
            text_column(row, 0, FilesystemPath::new)
        })?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let head_moves = if is_git && purpose.is_none() {
        let parse = |text| {
            GitObjectId::new(text).ok_or(super::StoredCheckpointMemberInvalid("command HEAD"))
        };
        snapshot
            .prepare_cached(HEAD_MOVES)?
            .query_map(bindings.params().as_slice(), |row| {
                Ok((
                    optional_text_column(row, 0, parse)?,
                    optional_text_column(row, 1, parse)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let mut after_images = HashMap::new();
    let mut links = HashMap::<_, Vec<_>>::new();
    let mut shadows = HashMap::new();
    let mut sources = Vec::new();
    let mut origins = HashMap::<FilesystemPath, Vec<usize>>::new();
    let mut resolved = HashMap::new();
    let mut changed = BTreeMap::<SessionId, BTreeSet<FilesystemPath>>::new();
    for row in snapshot
        .prepare_cached(&WRITES)?
        .query_map(bindings.params().as_slice(), |row| {
            let path = text_column(row, 1, FilesystemPath::new)?;
            let other = optional_text_column(row, 0, |text| SessionId::new(&text))?;
            if purpose.is_none()
                && let Some(write) = CheckpointWrite::read(row, 9, other.unwrap_or(session_id))?
            {
                let index = versions
                    .binary_search_by(|stored| stored.version.path.cmp(&path))
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                versions[index]
                    .history
                    .get_or_insert_default()
                    .writes
                    .push(write);
            }
            Ok((
                other,
                path,
                optional_text_column(row, 2, |text| serde_json::from_str::<RecordedImage>(&text))?,
                text_column(row, 4, closed_word::<CheckpointVersionKind>)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<u32>>(6)?,
                optional_text_column(row, 7, |text| ShadowId::parse(&text))?,
                text_column(row, 8, closed_word::<CheckpointVersionLeg>)?,
            ))
        })?
    {
        let (other, path, recorded, kind, hash, permissions, shadow, leg) = row?;
        if let Some(other) = other {
            changed.entry(other).or_default().insert(path.clone());
        }
        let image = if let Some(recorded) = recorded {
            let shared = other.is_some()
                && folder
                    .repository
                    .as_ref()
                    .is_some_and(|mount| mount.lineage_id != recorded.checkout.lineage_id);
            let key = (shared, serde_json::to_string(&recorded.checkout)?);
            let index = match resolved.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let source = restore_source(&snapshot, &folder, recorded.checkout, shared)?;
                    *entry.insert(source.map(|source| {
                        sources.push(source);
                        sources.len() - 1
                    }))
                }
            };
            index.and_then(|index| {
                let source = &sources[index].source;
                let limit = if leg == CheckpointVersionLeg::BringBack {
                    &source.checkout_root
                } else {
                    &source.execution_root
                };
                if !is_contained_at(folder.place.as_ref(), Path::new(path.as_str()), limit) {
                    return None;
                }
                let entries = origins.entry(path.clone()).or_default();
                if !entries.contains(&index) {
                    entries.push(index);
                }
                Some(recorded.image)
            })
        } else {
            None
        };
        // A later writer cannot turn the patch's checked no-op into a replacement.
        if after_images.get(&path) == Some(&AfterImage::RestoredPatch) {
            continue;
        }
        if image == Some(AfterImage::RestoredPatch) {
            let marker = match (other, point.is_bring_back()) {
                (None, true) => AfterImage::RestoredPatch,
                _ => AfterImage::Unverified,
            };
            after_images.insert(path, marker);
            continue;
        }
        // A later tool might have picked up an editor's intervening change. Only undo
        // a chain of writes where each before-image matches the previous result.
        let continuous = match (after_images.get(&path), kind) {
            (None, _) | (Some(AfterImage::Gone), CheckpointVersionKind::Created) => true,
            (Some(AfterImage::Regular { digest, mode }), CheckpointVersionKind::Copy) => {
                hash.as_ref() == Some(digest) && permissions == Some(*mode)
            }
            (
                Some(AfterImage::Large {
                    facts,
                    shadow: Some(expected),
                    mode,
                }),
                CheckpointVersionKind::Shadow,
            ) if other.is_none() && image.is_some() && facts.link_count == 1 => {
                let next = shadow.expect("a shadow version names a shadow");
                let before = read_shadow(&snapshot, session_id, next)?;
                if before.facts.as_ref() != Some(facts) {
                    false
                } else if next == *expected {
                    true
                } else {
                    // The preceding result can have a new identity after a helper
                    // restore. Its own clone still supplies the expected bytes.
                    shadows.insert(next, Ok(before));
                    shadows.entry(*expected).or_insert_with(|| {
                        read_shadow(&snapshot, session_id, *expected).map_err(|e| e.to_string())
                    });
                    links.entry(path.clone()).or_default().push(ShadowLink {
                        result: *expected,
                        next,
                        mode: *mode,
                    });
                    true
                }
            }
            _ => false,
        };
        // This restore holds only its own session's storage and volumes. A
        // different session can reclaim its clone even after this preview.
        let foreign_clone = other.is_some() && matches!(image, Some(AfterImage::Large { .. }));
        after_images.insert(
            path,
            if continuous && !foreign_clone {
                image.unwrap_or(AfterImage::Unverified)
            } else {
                AfterImage::Unverified
            },
        );
    }
    let also_changed_by = changed
        .into_iter()
        .map(|(session_id, paths)| SessionRestoreAlsoChanged {
            session_id,
            paths: paths.into_iter().collect(),
        })
        .collect();
    let mut commands_ran_after_point = false;
    let mut ignored = BTreeSet::new();
    let mut uncovered = Vec::new();
    let mut unfinished = Vec::new();
    let mut incomplete_anchor = false;
    if purpose.is_some() {
        for entry in snapshot
            .prepare_cached(WINDOWS)?
            .query_map(bindings.params().as_slice(), |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?))
            })?
        {
            commands_ran_after_point = true;
            let (folders, missing) = entry?;
            incomplete_anchor |= steers && missing;
            if let Some(json) = folders {
                ignored.extend(serde_json::from_str::<Vec<FilesystemPath>>(&json)?);
            }
        }
    }
    if let Some(FileRead::Preview(settled, bound, windows)) = purpose {
        for work in uncovered_work(&snapshot, settled, session_id, point, &later)? {
            uncovered.push(match work {
                UncoveredWork::Command(command)
                    if command.unfinished && windows.owns_window(&command.window_id) =>
                {
                    continue;
                }
                UncoveredWork::Command(command) => {
                    if command.unfinished {
                        unfinished.push((uncovered.len(), command.window_id));
                    }
                    SessionRestoreUncoveredWork::Command {
                        command: command.command,
                        tool_call_id: command.tool_call_id,
                    }
                }
                UncoveredWork::TurnEnd(turn) => SessionRestoreUncoveredWork::Turn {
                    opening_words: opening_words(&snapshot, turn.run_id, turn.turn_number, bound)?,
                    left_in: turn.left_in,
                    run_id: turn.run_id,
                    turn_number: turn.turn_number,
                    unchecked: turn.cause == UncapturedTurnCause::CaptureUnchecked,
                },
            });
        }
        uncovered.extend(
            failed_edits(&snapshot, session_id, point, &later)?
                .into_iter()
                .map(|edit| SessionRestoreUncoveredWork::Edit {
                    path: edit.path,
                    tool_call_id: edit.tool_call_id,
                }),
        );
    } else {
        for version in &mut versions {
            if let CheckpointVersionContent::Shadow { shadow_id, .. } = &version.version.content {
                let saved = read_shadow(&snapshot, session_id, *shadow_id)
                    .map_err(|error| error.to_string());
                if point.is_helper()
                    && let (Some(history), Ok(shadow)) = (&mut version.history, &saved)
                {
                    history.predecessor = Predecessor::read(
                        &snapshot,
                        &version.checkpoint_id,
                        version.sequence,
                        shadow,
                    )?;
                }
                shadows.insert(*shadow_id, saved);
            }
        }
        for image in after_images.values() {
            if let AfterImage::Large {
                shadow: Some(id), ..
            } = image
            {
                shadows.entry(*id).or_insert_with(|| {
                    read_shadow(&snapshot, session_id, *id).map_err(|error| error.to_string())
                });
            }
        }
    }
    let volumes = if shadows.is_empty() {
        Vec::new()
    } else {
        volume_folders(&snapshot, session_id)?
    };
    drop(snapshot);
    // The snapshot may predate a close that released its reservation
    // while we were reading. Only show genuinely abandoned windows.
    if !unfinished.is_empty() {
        let mut confirmed = reader
            .prepare_cached("SELECT covered IS 1 FROM checkpoint_commands WHERE window_id = ?1")?;
        for (index, id) in unfinished.into_iter().rev() {
            if confirmed.query_row([id.text().as_str()], |row| row.get::<_, bool>(0))? {
                uncovered.remove(index);
            }
        }
    }
    Ok(FilePlan {
        place: folder.place,
        session_id,
        checkout,
        checkout_root,
        mount: folder.repository.map(|repo| repo.repo_mount_id),
        sources,
        origins,
        versions,
        incomplete_anchor,
        omitted_mode: None,
        anchor_paths: HashSet::new(),
        after_images,
        links,
        shadows,
        volumes,
        is_git,
        bring_back: point.is_bring_back(),
        head_moves,
        unmerged: HashSet::new(),
        branch_moved,
        also_changed_by,
        commands_ran_after_point,
        ignored_folders: ignored.into_iter().collect(),
        uncovered,
    })
}

/// Follow only a verified move of the same repository. A new run, even with the
/// same run id or path, cannot replace a version's original checkout evidence.
pub(in crate::checkpoints) fn restore_source(
    reader: &Connection,
    folder: &SessionWorkingFolder,
    mut captured: RunCheckout,
    shared: bool,
) -> rusqlite::Result<Option<RunCheckout>> {
    let Some(repository) = &folder.repository else {
        return Ok(None);
    };
    // Another mount can share the same physical checkout. It must prove that
    // exact location on disk and can never inherit this mount's relocation.
    let same_lineage = captured.lineage_id == repository.lineage_id;
    if captured.place != folder.place
        || (!same_lineage
            && (!shared
                || captured.source.checkout_root.as_os_str() != repository.checkout().as_os_str()))
    {
        return Ok(None);
    }
    let Some(source) = captured.source.for_restore(
        reader,
        folder.place.as_ref(),
        repository,
        same_lineage && captured.repo_mount_id != repository.repo_mount_id,
    )?
    else {
        return Ok(None);
    };
    captured.source = source;
    Ok(Some(captured))
}
