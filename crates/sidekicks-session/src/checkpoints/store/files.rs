//! The metadata shared by an undo's dry run and the put-back, read on one snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreAlsoChanged, SessionRestoreUncoveredWork, SnapshotId,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_workspace::working_folder::read_working_folder;

use super::shadows::{Shadow, ShadowId, VolumeFolder, read_shadow, volume_folders};
use super::uncovered::{UncoveredWork, uncovered_work};
use super::{Checkpoint, ReachedBindings, StoredCheckpointVersion, failed_edits, versions_after};
use crate::checkpoints::after_images::AfterImage;
use crate::checkpoints::command_windows::CommandWindows;
use crate::checkpoints::put_back::PutBackError;
use crate::checkpoints::schema::{
    CheckpointVersionContent, CheckpointVersionKind, UncapturedTurnCause,
};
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
    "SELECT commands.ignored_folders
     FROM checkpoint_commands AS commands
     JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = commands.checkpoint_id
     WHERE ",
    available_checkpoints!()
);

// A branch change wins even where another window or edit recorded the earliest version.
const BRANCH_MOVED: &str = concat!(
    "SELECT DISTINCT versions.path
     FROM checkpoint_commands AS commands
     JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = commands.checkpoint_id
     JOIN checkpoint_versions AS versions ON versions.window_id = commands.window_id
        AND versions.checkpoint_id = commands.checkpoint_id
     WHERE commands.tree_after IS NOT NULL AND commands.head_before IS NOT commands.head_after
        AND ",
    available_checkpoints!()
);

const HEAD_MOVES: &str = concat!(
    "SELECT DISTINCT commands.head_before, commands.head_after
     FROM checkpoint_commands AS commands
     JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = commands.checkpoint_id
     WHERE commands.tree_after IS NOT NULL AND commands.head_before IS NOT commands.head_after
        AND ",
    available_checkpoints!()
);

// Combine the checkpoint's own writes with later changes in the same place. Keep the
// original image from versions_after, but protect the last result of each path.
const WRITES: &str = concat!(
    "WITH own AS (
        SELECT versions.path, versions.after_image, versions.rowid AS written,
               versions.kind, versions.copy_hash, versions.permissions, versions.shadow_id
        FROM session_checkpoints AS checkpoints
        JOIN checkpoint_versions AS versions ON versions.checkpoint_id = checkpoints.checkpoint_id
        WHERE ",
    available_checkpoints!(),
    ")
    SELECT NULL AS session_id, path, after_image, written, kind, copy_hash, permissions, shadow_id
    FROM own
    UNION ALL
    SELECT other.session_id, changes.path, changes.after_image, changes.rowid,
           changes.kind, changes.copy_hash, changes.permissions, changes.shadow_id
     FROM (SELECT DISTINCT path FROM own) AS paths
     JOIN checkpoint_versions AS changes ON changes.path = paths.path
     JOIN session_checkpoints AS other ON other.checkpoint_id = changes.checkpoint_id
     JOIN sessions AS other_session ON other_session.id = other.session_id
     WHERE other.session_id <> @sessionId
       AND other_session.place IS (SELECT place FROM sessions WHERE id = @sessionId)
       AND changes.recorded_at >= (SELECT created_at FROM session_checkpoints
                                  WHERE session_id = @sessionId AND run_id = @runId
                                    AND epoch = @epoch AND position = @position LIMIT 1)
    ORDER BY written"
);

/// A file restore's before-images and the windows and other sessions that can rule them out.
#[derive(serde::Serialize, serde::Deserialize)]
pub(in crate::checkpoints) struct FilePlan {
    /// The place where the checked paths have meaning.
    pub(in crate::checkpoints) place: Option<sidekicks_contracts::place::Place>,
    /// The session that owns the images.
    pub(in crate::checkpoints) session_id: SessionId,
    /// The working folder to resolve the recorded absolute paths against.
    pub(in crate::checkpoints) checkout: Option<PathBuf>,
    /// The checkout above a working subfolder. A fork relocates paths from this root.
    pub(in crate::checkpoints) checkout_root: Option<PathBuf>,
    /// One earliest version per path, in path order.
    pub(in crate::checkpoints) versions: Vec<StoredCheckpointVersion>,
    /// The last state recorded for each path. Missing evidence never authorizes a write.
    pub(in crate::checkpoints) after_images: HashMap<FilesystemPath, AfterImage>,
    /// Large files, including those superseded at a later capture.
    pub(in crate::checkpoints) shadows: HashMap<ShadowId, Result<Shadow, String>>,
    /// The folders this session owns on other volumes.
    pub(in crate::checkpoints) volumes: Vec<VolumeFolder>,
    /// Whether this checkout has a real Git index.
    pub(in crate::checkpoints) is_git: bool,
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

/// The oldest capture this undo still needs to see closed, if any.
pub(in crate::checkpoints) fn first_open_window(
    reader: &Connection,
    point: &Checkpoint,
) -> rusqlite::Result<Option<super::CommandWindowId>> {
    let later = point.later_runs(reader)?;
    let bindings = ReachedBindings::new(point.session_id, point, &later);
    let mut statement = reader.prepare_cached(concat!(
        "SELECT commands.window_id FROM checkpoint_commands AS commands
         JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = commands.checkpoint_id
         WHERE commands.ended_at IS NULL AND ",
        reached_checkpoints!(),
        " ORDER BY commands.rowid LIMIT 1"
    ))?;
    statement
        .query_row(bindings.params().as_slice(), |row| {
            text_column(row, 0, |text| super::CommandWindowId::parse(&text))
        })
        .optional()
}

/// Reads the same reach as the conversation, with coverage details only for a preview.
pub(in crate::checkpoints) fn read_file_plan(
    reader: &Connection,
    point: &Checkpoint,
    preview: Option<(LastRunSettled, i64, &CommandWindows)>,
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
        .map(|mount| mount.checkout().to_owned())
        .filter(|root| {
            folder
                .working_folder
                .as_ref()
                .is_some_and(|folder| folder.starts_with(root))
        });
    let checkout = match (&checkout_root, point.is_bring_back()) {
        (Some(root), true) => Some(root.clone()),
        _ => folder.working_folder,
    };
    let later = point.later_runs(&snapshot)?;
    let versions = versions_after(&snapshot, session_id, point, &later)?;
    let bindings = ReachedBindings::new(session_id, point, &later);
    let branch_moved = snapshot
        .prepare_cached(BRANCH_MOVED)?
        .query_map(bindings.params().as_slice(), |row| {
            text_column(row, 0, FilesystemPath::new)
        })?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let head_moves = if is_git && preview.is_none() {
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
    let mut changed = BTreeMap::<SessionId, BTreeSet<FilesystemPath>>::new();
    for row in snapshot
        .prepare_cached(WRITES)?
        .query_map(bindings.params().as_slice(), |row| {
            Ok((
                optional_text_column(row, 0, |text| SessionId::new(&text))?,
                text_column(row, 1, FilesystemPath::new)?,
                optional_text_column(row, 2, |text| serde_json::from_str::<AfterImage>(&text))?,
                text_column(row, 4, closed_word::<CheckpointVersionKind>)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<u32>>(6)?,
                optional_text_column(row, 7, |text| ShadowId::parse(&text))?,
            ))
        })?
    {
        let (other, path, image, kind, hash, permissions, shadow) = row?;
        if let Some(other) = other {
            changed.entry(other).or_default().insert(path.clone());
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
                    ..
                }),
                CheckpointVersionKind::Shadow,
            ) => {
                let shadow = read_shadow(
                    &snapshot,
                    other.unwrap_or(session_id),
                    shadow.expect("a shadow version names a shadow"),
                )?;
                // Reusing the very same clone links both observations. Raw
                // timestamp equality alone cannot establish continuity.
                shadow.shadow_id == *expected && shadow.facts.as_ref() == Some(facts)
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
    let mut shadows = HashMap::new();
    let mut volumes = Vec::new();
    if let Some((settled, bound, windows)) = preview {
        for entry in snapshot
            .prepare_cached(WINDOWS)?
            .query_map(bindings.params().as_slice(), |row| {
                row.get::<_, Option<String>>(0)
            })?
        {
            commands_ran_after_point = true;
            if let Some(json) = entry? {
                ignored.extend(serde_json::from_str::<Vec<FilesystemPath>>(&json)?);
            }
        }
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
        for version in &versions {
            if let CheckpointVersionContent::Shadow { shadow_id, .. } = &version.version.content {
                shadows.insert(
                    *shadow_id,
                    read_shadow(&snapshot, session_id, *shadow_id)
                        .map_err(|error| error.to_string()),
                );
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
        if !shadows.is_empty() {
            volumes = volume_folders(&snapshot, session_id)?;
        }
    }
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
        versions,
        after_images,
        shadows,
        volumes,
        is_git,
        head_moves,
        unmerged: HashSet::new(),
        branch_moved,
        also_changed_by,
        commands_ran_after_point,
        ignored_folders: ignored.into_iter().collect(),
        uncovered,
    })
}
