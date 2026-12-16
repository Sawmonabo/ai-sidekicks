//! The checkpoint part of a project move. Earlier unavailable captures keep their first cause
//! and old folder, even across further moves.

use std::sync::LazyLock;

use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_workspace::repo::mount::reattach::moved_captures::{
    CheckpointRelocation, CommonFolderColumn, ProjectMove, RUN_CONTEXT_COMMON_FOLDER,
};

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
           FROM run_execution_contexts AS context
           JOIN session_checkpoints AS point ON point.run_id = context.run_id
          WHERE {} AND context.git_common_dir IS NOT NULL
            AND point.checkpoint_id = (
              SELECT checkpoint_id FROM session_checkpoints
               WHERE run_id = point.run_id AND turn_number = point.turn_number
               ORDER BY position DESC, rowid DESC LIMIT 1)
         ON CONFLICT(run_id, turn_number) DO NOTHING",
        RUN_CONTEXT_COMMON_FOLDER.in_lineage
    )
});

// Both paths are absolute and canonical. The prefixes include the directory separator so
// neighboring folders with a longer name remain untouched. The restore rechecks every parent.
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
            AND checkpoint_id IN (
              SELECT point.checkpoint_id
                FROM run_execution_contexts AS context
                JOIN session_checkpoints AS point ON point.run_id = context.run_id
               WHERE {} AND NOT EXISTS (
                 SELECT 1 FROM checkpoint_uncaptured_turns AS missing
                  WHERE missing.run_id = point.run_id AND missing.turn_number = point.turn_number
                    AND missing.left_in IS NOT NULL))",
        RUN_CONTEXT_COMMON_FOLDER.in_lineage
    )
});

fn move_checkpoints(movement: &ProjectMove<'_>) -> Vec<WriteStatement> {
    let mut bindings = vec![
        text_binding("@lineage_id", movement.lineage_id.text().as_str()),
        text_binding("@root", &movement.from.to_string_lossy()),
    ];
    let sql = if let Some(to) = movement.to {
        bindings.extend([
            text_binding("@destination", &to.to_string_lossy()),
            text_binding("@old", &movement.from.join("").to_string_lossy()),
            text_binding("@new", &to.join("").to_string_lossy()),
        ]);
        MOVE_VERSIONS_SQL.as_str()
    } else {
        bindings.extend([
            text_binding("@cause", UncapturedTurnCause::LeftBehind.into()),
            text_binding("@now", movement.at.as_str()),
        ]);
        LEAVE_TURNS_SQL.as_str()
    };
    vec![WriteStatement {
        sql: sql.into(),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: None,
    }]
}
