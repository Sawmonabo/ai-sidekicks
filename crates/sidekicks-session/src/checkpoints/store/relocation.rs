//! The checkpoint part of a project move. Earlier unavailable captures keep their first cause
//! and old folder, even across further moves.

use std::path::Path;
use std::sync::LazyLock;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_workspace::git::worktree::moved_tree::TreeMoveWrite;
use sidekicks_workspace::repo::mount::reattach::moved_captures::{
    CheckpointRelocation, CommonFolderColumn, ProjectMove, RUN_CONTEXT_COMMON_FOLDER,
};
use sidekicks_workspace::wsl::join;

use crate::checkpoints::schema::UncapturedTurnCause;

/// The command windows and undo points that follow a project across mounts.
pub const CHECKPOINT_RELOCATION: CheckpointRelocation = CheckpointRelocation {
    commands: CommonFolderColumn {
        table: "checkpoint_commands",
        column: "git_common_dir",
        carried: "checkpoint_id NOT IN (
            SELECT checkpoint_id FROM session_checkpoints
             WHERE session_id IN (SELECT value FROM json_each(@left, '$.sessions')))",
        in_lineage: "repo_mount_id IN (SELECT id FROM repo_mounts WHERE lineage_id = @lineage_id)",
    },
    statements: move_checkpoints,
    settle: settle_versions,
};

// A turn's last checkpoint covers its steers as well. A genuinely missed capture keeps the
// original failure, and a second move never changes where the first one left its captures.
static LEAVE_TURNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO checkpoint_uncaptured_turns
          (run_id, turn_number, checkpoint_id, cause, left_in, ended_at)
         SELECT point.run_id, point.turn_number, point.checkpoint_id, @cause, @root, @now
           FROM session_checkpoints AS point
           LEFT JOIN run_execution_contexts AS context ON point.run_id = context.run_id
          WHERE (({} AND context.git_common_dir IS NOT NULL) OR
                 (point.run_id = point.checkpoint_id AND EXISTS (
                    SELECT 1 FROM checkpoint_versions AS version
                     WHERE version.checkpoint_id = point.checkpoint_id
                       AND json_extract(version.after_image, '$.checkout.lineage_id')
                            = @lineage_id)))
            AND point.created_at <= @now
            AND (@sessions IS NULL OR point.session_id IN (SELECT value FROM json_each(@sessions)))
            AND point.checkpoint_id = (
              SELECT checkpoint_id FROM session_checkpoints
               WHERE run_id = point.run_id AND turn_number = point.turn_number
               ORDER BY position DESC, rowid DESC LIMIT 1)
         ON CONFLICT(run_id, turn_number) DO UPDATE SET cause = excluded.cause,
           left_in = excluded.left_in, ended_at = excluded.ended_at,
           checkpoint_id = excluded.checkpoint_id
           WHERE checkpoint_uncaptured_turns.cause = '{}'",
        RUN_CONTEXT_COMMON_FOLDER.in_lineage,
        <&'static str>::from(UncapturedTurnCause::CaptureUnchecked)
    )
});

// All versions of a moving lineage wait for settlement, including a linked
// checkout outside the project. Rebase only files under the old root. A
// worktree-only move keeps its narrower path and registration selection.
static MOVE_VERSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE checkpoint_versions
            SET move_origin = CASE WHEN @lineage_id IS NULL THEN move_origin
                  ELSE coalesce(move_origin, json_object('lineage', @lineage_id,
                          'path', path, 'parent', parent_real_path)) END,
                path = CASE WHEN substr(path, 1, length(@old)) = @old
                       THEN @new || substr(path, length(@old) + 1) ELSE path END,
                parent_real_path = CASE
                  WHEN substr(path, 1, length(@old)) <> @old THEN parent_real_path
                  WHEN parent_real_path = @root THEN @destination
                  WHEN substr(parent_real_path, 1, length(@old)) = @old
                  THEN @new || substr(parent_real_path, length(@old) + 1)
                  ELSE parent_real_path END
          WHERE (@lineage_id IS NOT NULL OR substr(path, 1, length(@old)) = @old)
            AND (json_extract(after_image, '$.checkout.lineage_id') = @lineage_id
              OR json_extract(after_image, '$.checkout.source.repository.Project.worktree_id')
                    = @tree
              OR (after_image IS NULL AND checkpoint_id IN (
                  SELECT point.checkpoint_id
                    FROM run_execution_contexts AS context
                    JOIN session_checkpoints AS point ON point.run_id = context.run_id
                   WHERE {} OR coalesce(context.worktree_id, context.bound_worktree_id) = @tree)))
            AND NOT EXISTS (
              SELECT 1 FROM session_checkpoints AS point
                JOIN checkpoint_uncaptured_turns AS missing
                  ON missing.run_id = point.run_id AND missing.turn_number = point.turn_number
               WHERE point.checkpoint_id = checkpoint_versions.checkpoint_id
                 AND missing.left_in IS NOT NULL)",
        RUN_CONTEXT_COMMON_FOLDER.in_lineage
    )
});

// Keep the first paths until the newest move settles. A parent outside the
// project or a path already in the destination cannot be inferred from prefixes.
fn settle_versions(lineage: RepoMountId, failed: Option<&[SessionId]>) -> WriteStatement {
    WriteStatement {
        sql: "UPDATE checkpoint_versions AS version
              SET path = CASE WHEN failed THEN move_origin ->> '$.path' ELSE path END,
                  parent_real_path = CASE WHEN failed THEN move_origin ->> '$.parent'
                                          ELSE parent_real_path END,
                  move_origin = NULL
             FROM (SELECT checkpoint_id, @sessions IS NULL OR
                         session_id IN (SELECT value FROM json_each(@sessions)) AS failed
                     FROM session_checkpoints) AS point
            WHERE version.checkpoint_id = point.checkpoint_id
              AND move_origin ->> '$.lineage' = @lineage_id"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@lineage_id", lineage.text().as_str()),
            nullable_text_binding("@sessions", sessions_json(failed).as_deref()),
        ]),
        expected_row_count: None,
    }
}

fn sessions_json(sessions: Option<&[SessionId]>) -> Option<String> {
    sessions.map(|ids| serde_json::to_string(ids).expect("session IDs are text"))
}

fn move_versions(
    place: Option<&Place>,
    from: &Path,
    to: &Path,
    lineage: Option<&str>,
    tree: Option<&str>,
) -> WriteStatement {
    WriteStatement {
        sql: MOVE_VERSIONS_SQL.as_str().into(),
        bindings: StatementBindings::Named(vec![
            nullable_text_binding("@lineage_id", lineage),
            nullable_text_binding("@tree", tree),
            text_binding("@root", &from.to_string_lossy()),
            text_binding("@destination", &to.to_string_lossy()),
            text_binding("@old", &join(place, from, "").to_string_lossy()),
            text_binding("@new", &join(place, to, "").to_string_lossy()),
        ]),
        expected_row_count: None,
    }
}

/// Follow a verified linked tree in the same transaction as its workspace and registration.
pub(crate) fn move_tree_versions(movement: &TreeMoveWrite<'_>) -> WriteStatement {
    move_versions(
        movement.place,
        movement.old_root,
        movement.new_root,
        None,
        Some(movement.tree.text().as_str()),
    )
}

fn move_checkpoints(movement: &ProjectMove<'_>) -> Vec<WriteStatement> {
    let lineage = movement.lineage_id.text();
    vec![match movement.to {
        Some(to) => move_versions(
            movement.place,
            movement.from,
            to,
            Some(lineage.as_str()),
            None,
        ),
        None => WriteStatement {
            sql: LEAVE_TURNS_SQL.as_str().into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@lineage_id", lineage.as_str()),
                text_binding("@root", &movement.from.to_string_lossy()),
                text_binding("@cause", UncapturedTurnCause::LeftBehind.into()),
                text_binding("@now", movement.at.as_str()),
                nullable_text_binding(
                    "@sessions",
                    sessions_json(movement.left_sessions).as_deref(),
                ),
            ]),
            expected_row_count: None,
        },
    }]
}
