//! The metadata shared by an undo's dry run and the put-back, read on one snapshot.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreAlsoChanged, SessionRestoreUncoveredWork,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_workspace::working_folder::read_working_folder;

use super::shadows::{Shadow, ShadowId, VolumeFolder, read_shadow, volume_folders};
use super::uncovered::{UncoveredWork, uncovered_work};
use super::{Checkpoint, ReachedBindings, StoredCheckpointVersion, failed_edits, versions_after};
use crate::checkpoints::put_back::PutBackError;
use crate::checkpoints::schema::{CheckpointVersionContent, UncapturedTurnCause};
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

const ALSO_CHANGED: &str = concat!(
    "SELECT DISTINCT other.session_id, changes.path
     FROM session_checkpoints AS checkpoints
     JOIN checkpoint_versions AS versions ON versions.checkpoint_id = checkpoints.checkpoint_id
     JOIN checkpoint_versions AS changes ON changes.path = versions.path
     JOIN session_checkpoints AS other ON other.checkpoint_id = changes.checkpoint_id
     JOIN sessions AS other_session ON other_session.id = other.session_id
     WHERE other.session_id <> @sessionId
       AND other_session.place IS (SELECT place FROM sessions WHERE id = @sessionId)
       AND changes.recorded_at >= (SELECT created_at FROM session_checkpoints
                                  WHERE session_id = @sessionId AND run_id = @runId
                                    AND epoch = @epoch AND position = @position LIMIT 1)
       AND ",
    available_checkpoints!(),
    " ORDER BY other.session_id, changes.path"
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
    /// Large files, including those superseded at a later capture.
    pub(in crate::checkpoints) shadows: HashMap<ShadowId, Result<Shadow, String>>,
    /// The folders this session owns on other volumes.
    pub(in crate::checkpoints) volumes: Vec<VolumeFolder>,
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

/// Whether any capture an undo needs has yet to commit its close.
pub(in crate::checkpoints) fn has_open_windows(
    reader: &Connection,
    point: &Checkpoint,
) -> rusqlite::Result<bool> {
    let later = point.later_runs(reader)?;
    let bindings = ReachedBindings::new(point.session_id, point, &later);
    let mut statement = reader.prepare_cached(concat!(
        "SELECT EXISTS (SELECT 1 FROM checkpoint_commands AS commands
         JOIN session_checkpoints AS checkpoints ON checkpoints.checkpoint_id = commands.checkpoint_id
         WHERE commands.ended_at IS NULL AND ",reached_checkpoints!(),")"
    ))?;
    statement.query_row(bindings.params().as_slice(), |row| row.get(0))
}

/// Reads the same reach as the conversation, with coverage details only for a preview.
pub(in crate::checkpoints) fn read_file_plan(
    reader: &Connection,
    point: &Checkpoint,
    preview: Option<(LastRunSettled, i64)>,
) -> Result<FilePlan, PutBackError> {
    let snapshot = reader.unchecked_transaction()?;
    let session_id = point.session_id;
    let folder = read_working_folder(&snapshot, &session_id)?;
    let checkout_root = folder
        .repository
        .map(|mount| mount.checkout_root.unwrap_or(mount.repository_root))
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
    let mut also_changed_by: Vec<SessionRestoreAlsoChanged> = Vec::new();
    for change in
        snapshot
            .prepare_cached(ALSO_CHANGED)?
            .query_map(bindings.params().as_slice(), |row| {
                Ok((
                    text_column(row, 0, |text| SessionId::new(&text))?,
                    text_column(row, 1, FilesystemPath::new)?,
                ))
            })?
    {
        let (other, path) = change?;
        if let Some(last) = also_changed_by.last_mut()
            && last.session_id == other
        {
            last.paths.push(path);
        } else {
            also_changed_by.push(SessionRestoreAlsoChanged {
                session_id: other,
                paths: vec![path],
            });
        }
    }
    let mut commands_ran_after_point = false;
    let mut ignored = BTreeSet::new();
    let mut uncovered = Vec::new();
    let mut shadows = HashMap::new();
    let mut volumes = Vec::new();
    if let Some((settled, bound)) = preview {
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
                UncoveredWork::Command(command) => SessionRestoreUncoveredWork::Command {
                    command: command.command,
                    tool_call_id: command.tool_call_id,
                },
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
        if !shadows.is_empty() {
            volumes = volume_folders(&snapshot, session_id)?;
        }
    }
    Ok(FilePlan {
        place: folder.place,
        session_id,
        checkout,
        checkout_root,
        versions,
        shadows,
        volumes,
        branch_moved,
        also_changed_by,
        commands_ran_after_point,
        ignored_folders: ignored.into_iter().collect(),
        uncovered,
    })
}
