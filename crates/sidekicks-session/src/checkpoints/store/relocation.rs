//! The checkpoint part of a project move. Earlier unavailable captures keep their first cause
//! and old folder, even across further moves.

use std::path::Path;
use std::sync::LazyLock;

use sidekicks_contracts::place::Place;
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
        in_lineage: "repo_mount_id IN (SELECT id FROM repo_mounts WHERE lineage_id = @lineage_id)",
    },
    statements: move_checkpoints,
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
            AND point.checkpoint_id = (
              SELECT checkpoint_id FROM session_checkpoints
               WHERE run_id = point.run_id AND turn_number = point.turn_number
               ORDER BY position DESC, rowid DESC LIMIT 1)
         ON CONFLICT(run_id, turn_number) DO NOTHING",
        RUN_CONTEXT_COMMON_FOLDER.in_lineage
    )
});

// Both paths are absolute and canonical. The prefixes include the directory separator so
// neighboring folders with a longer name remain untouched. Keep the original identity
// unchanged. A cloud patch has no run context, and a run can later change folders.
static MOVE_VERSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE checkpoint_versions
            SET path = @new || substr(path, length(@old) + 1),
                parent_real_path = CASE
                  WHEN parent_real_path = @root THEN @destination
                  WHEN substr(parent_real_path, 1, length(@old)) = @old
                  THEN @new || substr(parent_real_path, length(@old) + 1)
                  ELSE parent_real_path END
          WHERE substr(path, 1, length(@old)) = @old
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
            ]),
            expected_row_count: None,
        },
    }]
}
