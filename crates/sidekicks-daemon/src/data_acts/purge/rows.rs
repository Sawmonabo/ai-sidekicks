//! What a session's purge reads and writes in the database: the mark and its hand-off guard, the
//! reads of what its files and its receipt need, and the one write that deletes every row naming
//! the session and releases each managed folder it holds. A chat folder's file versions are the
//! folder's: a holder's purge hands the ones it recorded to the folder's earliest surviving holder,
//! and the last holder's deletes them all with their payload references.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_artifact::payload_store::{ContentHash, NotAContentHash};
use sidekicks_artifact::publish::workflow::detach_kept_values_statement;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::plan::{PlanHandOffFailedPayload, PlanHandOffStep};
use sidekicks_contracts::repo::mount::WorkspaceState;
use sidekicks_contracts::run::queue::PlanMessageKind;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::worktree::lifecycle::WorktreeState;
use sidekicks_session::checkpoints::store::shadows::{
    VolumeFolder, insert_owed_folder_statement, volume_folders,
};
use sidekicks_session::create::hand_off::{request_hand_off_end_statement, seed_not_admitted_sql};
use sidekicks_session::directory::lookups::never_activated_sql;
use sidekicks_session::groups::store::remove_empty_groups_of_session_project_statement;
use sidekicks_session::messaging::exchanges::DELETE_SESSION_EXCHANGES_SQL;
use sidekicks_session::messaging::paused_queue::{
    DELETE_SESSION_OPEN_SENDS_SQL, DELETE_SESSION_PAUSED_MESSAGES_SQL,
};
use sidekicks_session::messaging::reminders::DELETE_SESSION_REMINDERS_SQL;
use sidekicks_session::messaging::waits::DELETE_SESSION_WAITS_SQL;
use sidekicks_session::questions::projection::QuestionsProjection;
use sidekicks_session::queue_store::plan_message::plan_message_item_sql;
use sidekicks_session::run::ids::SESSION_RUN_IDS_SQL;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, json_list_value, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::events::projection::SessionProjection as _;
use sidekicks_store::events::session::ownership::writable_statement;
use sidekicks_workflow::runs::deletion::workflow_run_deletion_statements;
use sidekicks_workspace::folder::canonical_path::folder_key;
use sidekicks_workspace::folder::usage::earliest_live_holder_sql;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::worktree::occupancy::workspace_tree_id;
use sidekicks_workspace::repo::mount::service::held_folders::{
    HeldManagedFolder, held_managed_folder_guard, held_managed_folder_release_statements,
    read_held_managed_folders,
};

/// The statements the purge's reads prepare, counted into the read pool's statement capacity.
pub(crate) const SESSION_PURGE_STATEMENT_CAPACITY: usize = 9;

/// The mark first checks ownership, including for a damaged session with no row.
pub(super) const OWNERSHIP_GUARD_INDEX: usize = 0;

/// The guard that no hand-off of a plan the session made waits on its seed.
pub(super) const HAND_OFF_GUARD_INDEX: usize = 1;

/// The position of the mark itself, in the mark's write.
pub(super) const MARK_INDEX: usize = 2;

/// The position of the guard that the session is still marked for purging, or still has no row, in
/// the delete's write.
pub(super) const MARKED_GUARD_INDEX: usize = 0;

/// The position of the guard that no event of the session lies past the receipt's range.
pub(super) const UPPER_BOUND_GUARD_INDEX: usize = 1;

/// The position of the first held folder's guard in the delete's write, one guard per folder in
/// the order the files stage read them.
pub(super) const FOLDER_GUARDS_START_INDEX: usize = 3;

/// The deletion guard that requires a pending seed withdrawal to have finished.
pub(super) const SEED_GUARD_INDEX: usize = 2;
static SEED_GUARD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 WHERE NOT EXISTS (
      SELECT 1 FROM session_hand_offs AS hand_off JOIN plans ON plans.id = hand_off.plan_id
       WHERE hand_off.session_id = @sessionId AND {})",
        seed_not_admitted_sql("hand_off")
    )
});

// No hand-off names the session as its planning session while the fresh session's seed has no
// queue item, so the planning session stands until the seed's transcript and manifest are written.
static UNFINISHED_HAND_OFF: LazyLock<String> = LazyLock::new(|| {
    format!(
        "FROM session_hand_offs AS hand_off
      WHERE hand_off.planning_session_id = @sessionId
        AND NOT EXISTS (
          SELECT 1 FROM queue_items AS item
           WHERE item.session_id = hand_off.session_id AND {})",
        plan_message_item_sql(
            "item",
            "hand_off.plan_id",
            &format!("'{}'", <&'static str>::from(PlanMessageKind::Seed)),
        )
    )
});

static HAND_OFF_GUARD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 WHERE NOT EXISTS (SELECT 1 {})",
        *UNFINISHED_HAND_OFF
    )
});

static UNFINISHED_DETAILS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT hand_off.session_id,
        (SELECT hand_off_failure FROM plans WHERE id = hand_off.plan_id),
        (SELECT state FROM sessions WHERE id = hand_off.session_id)
     {} ORDER BY hand_off.session_id LIMIT 1",
        *UNFINISHED_HAND_OFF
    )
});

/// The hand-off that refused the mark. A concurrent seed or withdrawal can clear it.
pub(super) fn unfinished_hand_off(
    reader: &Connection,
    planning: SessionId,
) -> Result<Option<(SessionId, PlanHandOffStep)>, PurgeReadError> {
    Ok(reader
        .prepare_cached(&UNFINISHED_DETAILS)?
        .query_row(
            named_params! {"@sessionId": planning.text().as_str()},
            |row| {
                let fresh = text_column(row, 0, |id| SessionId::new(&id))?;
                let failure: Option<PlanHandOffFailedPayload> =
                    optional_text_column(row, 1, |text| serde_json::from_str(&text))?;
                let state: Option<SessionState> = optional_text_column(row, 2, closed_word)?;
                let step = failure.map_or_else(
                    || match state {
                        None => PlanHandOffStep::Birth,
                        Some(SessionState::Active) => PlanHandOffStep::SeedMessage,
                        Some(_) => PlanHandOffStep::Bind,
                    },
                    |failure| failure.step,
                );
                Ok((fresh, step))
            },
        )
        .optional()?)
}

static MARK_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE sessions SET state = '{}', updated_at = @now WHERE id = @sessionId AND state IN",
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

const WORKFLOW_RUN_IDS_SQL: &str =
    "SELECT run.id, version.definition_id, COALESCE(mount.place,session.place)
  FROM workflow_runs AS run
  JOIN workflow_versions AS version ON version.id = run.workflow_version_id
  JOIN sessions session ON session.id=run.session_id
  LEFT JOIN run_execution_contexts context ON context.run_id=run.id
  LEFT JOIN workspaces workspace ON workspace.id=context.workspace_id
  LEFT JOIN repo_mounts mount ON mount.id=workspace.repo_mount_id
  WHERE run.session_id = @sessionId";

// The payloads the session's manifests name, and those of the versions of the chat folders whose
// mounts `@lastHeldMountIds` lists and of those versions' first-page pictures.
const PAYLOAD_HASHES_SQL: &str = "
  SELECT refs.storage_path
    FROM artifact_payload_refs AS refs
    JOIN artifact_manifests AS manifest ON manifest.id = refs.manifest_id
   WHERE manifest.session_id = @sessionId
  UNION
  SELECT refs.storage_path
    FROM json_each(@lastHeldMountIds) AS mount
    JOIN artifact_manifests AS manifest
      ON manifest.repo_mount_id = mount.value AND manifest.workspace_path IS NOT NULL
    JOIN artifact_payload_refs AS refs ON refs.manifest_id = manifest.id
  UNION
  SELECT refs.storage_path
    FROM json_each(@lastHeldMountIds) AS mount
    JOIN artifact_manifests AS version
      ON version.repo_mount_id = mount.value AND version.workspace_path IS NOT NULL
    JOIN artifact_manifests AS first_page ON first_page.first_page_of = version.id
    JOIN artifact_payload_refs AS refs ON refs.manifest_id = first_page.id";

// The versions of a chat folder the session recorded, with their first-page pictures, handed to
// the folder's earliest surviving holder, of the other chats holding it, as a chat folder's origin
// is read.
static REHOME_FOLDER_VERSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE artifact_manifests
    SET session_id = {}
  WHERE session_id = @sessionId
    AND ((repo_mount_id = @repoMountId AND workspace_path IS NOT NULL)
      OR first_page_of IN (SELECT id FROM artifact_manifests
                            WHERE repo_mount_id = @repoMountId AND workspace_path IS NOT NULL))",
        earliest_live_holder_sql("@repoMountId", Some("@sessionId"))
    )
});

// Every version of a chat folder and its first-page picture, references before the manifests
// they name and each picture before the version it shows.
const DELETE_FOLDER_VERSIONS_SQL: [&str; 3] = [
    "DELETE FROM artifact_payload_refs WHERE manifest_id IN
       (SELECT id FROM artifact_manifests
         WHERE (repo_mount_id = @repoMountId AND workspace_path IS NOT NULL)
            OR first_page_of IN (SELECT id FROM artifact_manifests
                                  WHERE repo_mount_id = @repoMountId
                                    AND workspace_path IS NOT NULL))",
    "DELETE FROM artifact_manifests WHERE first_page_of IN
       (SELECT id FROM artifact_manifests
         WHERE repo_mount_id = @repoMountId AND workspace_path IS NOT NULL)",
    "DELETE FROM artifact_manifests
      WHERE repo_mount_id = @repoMountId AND workspace_path IS NOT NULL",
];

const EVENT_RANGE_SQL: &str = "
  SELECT MIN(sequence), MAX(sequence) FROM session_events WHERE session_id = @sessionId";

const LINKED_SESSIONS_SQL: &str = "
  SELECT target_session_id FROM session_links WHERE source_session_id = @sessionId
  UNION
  SELECT source_session_id FROM session_links WHERE target_session_id = @sessionId";

// The session's worktrees that may go once their folders are checked: retired and cleaned off
// disk, or failed at creation. Check references after deleting the purged
// session’s own runs and branches in the write.
static GONE_WORKTREE_PREDICATE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "created_by_session_id = @sessionId
       AND ((state = '{retired}' AND cleaned_at IS NOT NULL) OR state = '{failed}')",
        retired = <&'static str>::from(WorktreeState::Retired),
        failed = <&'static str>::from(WorktreeState::Failed),
    )
});

static GONE_WORKTREE_CANDIDATES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, state, fs_root,
                (SELECT place FROM repo_mounts WHERE id = worktrees.repo_mount_id)
         FROM worktrees WHERE {}",
        *GONE_WORKTREE_PREDICATE
    )
});

// Only a personal checkout has no recorded id to compare in the purge write.
const PENDING_WORKING_FOLDERS_SQL: &str = "SELECT pending_working_folder, place FROM sessions
  WHERE id <> @sessionId AND pending_working_folder IS NOT NULL AND pending_worktree_id IS NULL";

static MARKED_GUARD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM sessions WHERE id = @sessionId AND state = '{}'",
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

const ABSENT_GUARD_SQL: &str =
    "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM sessions WHERE id = @sessionId)";

const UPPER_BOUND_GUARD_SQL: &str = "
  SELECT 1 FROM session_events WHERE session_id = @sessionId AND sequence > @lastSequence LIMIT 1";

// The rows keyed by one of the session's runs, each up to the run id it is matched on; the run
// ids are found through the session's runs and its log, so these go before both.
const RUN_KEYED_DELETES: [&str; 5] = [
    "DELETE FROM interventions WHERE target_run_id",
    "DELETE FROM send_now_requests WHERE target_run_id",
    "DELETE FROM runtime_bindings WHERE run_id",
    "DELETE FROM command_receipts WHERE run_id",
    "DELETE FROM checkpoint_turn_end_marks WHERE run_id",
];

// The session's own deletes after its run-keyed ones, up to its row, in foreign-key order: a
// snapshot and a recovery checkpoint name the event they reflect, an ask goes after its answer and
// after the gate answers found through it, a plan before the artifact that keeps its text, and an
// artifact after the reference to its payload. The orphaned answers of a card or a question go
// beside the asks they answer, the person's words with them. A checkpoint's versions go first, then
// a window's links to the shadows it stood on, then the windows and the uncaptured turn ends, then
// the checkpoints, then the shadows, which a version or a link names. The agent tree goes in one
// statement, each node with the children that name it; the agent verbs' handles name no row, so
// they go anywhere. The attention rows go after the machine's attention count is raised, so its
// readers drop the session's entries, and an entry's delivery before the entry it is found through.
// The messaging rows go at either end of a pair, a message held from the session or a wait on it
// among them. A fork of the session stays whole and names no parent once its parent is gone.
const DELETES_THROUGH_SESSION_ROW: &[&str] = &[
    "DELETE FROM session_snapshots WHERE session_id = @sessionId",
    "DELETE FROM recovery_checkpoints WHERE session_id = @sessionId",
    "DELETE FROM session_events WHERE session_id = @sessionId",
    "DELETE FROM session_drafts WHERE session_id = @sessionId",
    "DELETE FROM session_staged_attachments WHERE session_id = @sessionId",
    "DELETE FROM session_context_readings WHERE session_id = @sessionId",
    "DELETE FROM session_kept_schedules WHERE session_id = @sessionId",
    "DELETE FROM session_review_notes WHERE session_id = @sessionId",
    "DELETE FROM session_git_actions WHERE session_id = @sessionId",
    "DELETE FROM session_request_links WHERE session_id = @sessionId",
    "DELETE FROM session_review_submissions WHERE session_id = @sessionId",
    "DELETE FROM cloud_tasks WHERE session_id = @sessionId",
    "DELETE FROM cloud_submissions WHERE session_id = @sessionId",
    "DELETE FROM workflow_gate_resolutions WHERE approval_request_id IN
       (SELECT id FROM approval_requests WHERE session_id = @sessionId)",
    "DELETE FROM approval_resolutions WHERE request_id IN
       (SELECT id FROM approval_requests WHERE session_id = @sessionId)",
    "DELETE FROM approval_requests WHERE session_id = @sessionId",
    "DELETE FROM approval_rule_origins WHERE session_id = @sessionId",
    "DELETE FROM approval_correction_uses WHERE session_id = @sessionId",
    "DELETE FROM approval_orphaned_answers WHERE session_id = @sessionId",
    "DELETE FROM question_orphaned_answers WHERE session_id = @sessionId",
    "DELETE FROM reviewer_denials WHERE session_id = @sessionId",
    "DELETE FROM plans WHERE session_id = @sessionId",
    "DELETE FROM artifact_payload_refs WHERE manifest_id IN
       (SELECT id FROM artifact_manifests WHERE session_id = @sessionId)",
    "DELETE FROM artifact_manifests WHERE session_id = @sessionId",
    "DELETE FROM workflow_fix_sessions WHERE session_id = @sessionId",
    "DELETE FROM workflow_run_receipts WHERE session_id = @sessionId",
    "UPDATE workflow_definitions SET session_id = NULL WHERE session_id = @sessionId",
    "DELETE FROM workflow_payload_reservations WHERE session_id = @sessionId",
    "DELETE FROM session_restores WHERE session_id = @sessionId",
    "DELETE FROM session_restore_resends WHERE session_id = @sessionId",
    "DELETE FROM session_restore_cuts WHERE session_id = @sessionId",
    "DELETE FROM checkpoint_versions WHERE checkpoint_id IN
       (SELECT checkpoint_id FROM session_checkpoints WHERE session_id = @sessionId)",
    "DELETE FROM checkpoint_window_shadows WHERE shadow_id IN
       (SELECT shadow_id FROM checkpoint_shadows WHERE session_id = @sessionId)",
    "DELETE FROM checkpoint_commands WHERE checkpoint_id IN
       (SELECT checkpoint_id FROM session_checkpoints WHERE session_id = @sessionId)",
    "DELETE FROM checkpoint_uncaptured_turns WHERE checkpoint_id IN
       (SELECT checkpoint_id FROM session_checkpoints WHERE session_id = @sessionId)",
    "DELETE FROM session_checkpoints WHERE session_id = @sessionId",
    "DELETE FROM checkpoint_shadows WHERE session_id = @sessionId",
    "DELETE FROM checkpoint_volume_folders WHERE session_id = @sessionId",
    "DELETE FROM agent_tree_nodes WHERE session_id = @sessionId",
    "DELETE FROM agent_bridge_handles WHERE session_id = @sessionId",
    "DELETE FROM agent_hand_over_briefs WHERE session_id = @sessionId",
    "DELETE FROM agents WHERE session_id = @sessionId",
    "DELETE FROM session_voice_calls WHERE session_id = @sessionId",
    "DELETE FROM session_budgets WHERE session_id = @sessionId",
    "DELETE FROM session_tool_server_switch_offs WHERE session_id = @sessionId",
    "DELETE FROM usage_sightings WHERE session_id = @sessionId",
    "DELETE FROM runs WHERE session_id = @sessionId",
    "DELETE FROM projection_cursors WHERE session_id = @sessionId",
    "DELETE FROM session_console_state WHERE session_id = @sessionId",
    "DELETE FROM left_conversations WHERE session_id = @sessionId",
    "DELETE FROM session_links WHERE source_session_id = @sessionId
       OR target_session_id = @sessionId",
    "DELETE FROM session_tags WHERE session_id = @sessionId",
    "DELETE FROM session_related WHERE session_id = @sessionId
       OR related_session_id = @sessionId",
    "UPDATE attention_versions SET version = version + 1
       WHERE scope_key = '' AND EXISTS
         (SELECT 1 FROM attention_entries WHERE session_id = @sessionId)",
    "DELETE FROM attention_deliveries WHERE entry_id IN
       (SELECT id FROM attention_entries WHERE session_id = @sessionId)",
    "DELETE FROM attention_entries WHERE session_id = @sessionId",
    "DELETE FROM attention_seen WHERE session_id = @sessionId",
    "DELETE FROM attention_versions WHERE scope_key = @sessionId",
    DELETE_SESSION_EXCHANGES_SQL,
    DELETE_SESSION_OPEN_SENDS_SQL,
    DELETE_SESSION_PAUSED_MESSAGES_SQL,
    sidekicks_session::messaging::peers::PURGE,
    sidekicks_session::messaging::receipts::PURGE,
    sidekicks_session::messaging::receipts::PURGE_TERMINAL,
    sidekicks_session::messaging::webhooks::DELETE_SESSION_WEBHOOKS_SQL,
    DELETE_SESSION_WAITS_SQL,
    DELETE_SESSION_REMINDERS_SQL,
    "DELETE FROM session_delivery_notes WHERE session_id = @sessionId",
    "UPDATE sessions SET parent_session_id = NULL WHERE parent_session_id = @sessionId",
    "DELETE FROM sessions WHERE id = @sessionId",
];

// The deletes after the group the session leaves empty, which is found through the session's
// workspaces: every row naming a workspace goes before the workspace. A hand-off row goes with its
// fresh session; one naming the session as its planning session is the fresh session's and stays.
const DELETES_BEFORE_WORKTREES: [&str; 8] = [
    "DELETE FROM session_create_requests WHERE session_id = @sessionId",
    "DELETE FROM session_hand_offs WHERE session_id = @sessionId",
    "DELETE FROM session_convert_requests WHERE session_id = @sessionId",
    "DELETE FROM session_convert_files WHERE session_id = @sessionId",
    "DELETE FROM queue_items WHERE session_id = @sessionId",
    "DELETE FROM queue_limit_releases WHERE session_id = @sessionId",
    "DELETE FROM run_execution_contexts WHERE session_id = @sessionId
       OR workspace_id IN (SELECT id FROM workspaces WHERE session_id = @sessionId)",
    "DELETE FROM branch_contexts WHERE workspace_id IN
       (SELECT id FROM workspaces WHERE session_id = @sessionId)",
];

// The candidates the folder checks let go, the predicate tested again inside the write.
static GONE_WORKTREES_DELETE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "DELETE FROM worktrees WHERE id IN (SELECT value FROM json_each(@worktreeIds)) AND {}
       AND NOT EXISTS (SELECT 1 FROM branch_contexts WHERE worktree_id = worktrees.id)
       AND NOT EXISTS (SELECT 1 FROM run_execution_contexts
                        WHERE worktree_id = worktrees.id
                           OR (bound_worktree_id = worktrees.id AND released_at IS NULL))
       AND NOT EXISTS (SELECT 1 FROM sessions WHERE id <> @sessionId
                        AND pending_worktree_id = worktrees.id)
       AND NOT EXISTS (SELECT 1 FROM workspaces AS current
                        WHERE current.session_id <> @sessionId AND current.state <> '{}'
                          AND {} = worktrees.id)",
        *GONE_WORKTREE_PREDICATE,
        <&'static str>::from(WorkspaceState::Archived),
        workspace_tree_id("current"),
    )
});

const WORKSPACES_DELETE_SQL: &str = "DELETE FROM workspaces WHERE session_id = @sessionId";

/// The states a purge marks a session from, by the deletion that asks for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PurgeCaller {
    /// `Delete old data`: an archived or closed session, or one a failed purge left marked.
    Retention,
    /// `Delete session` on a session whose history is damaged: any state but `provisioning`,
    /// which only [`PurgeCaller::UnfinishedCreate`] takes.
    DamagedHistory,
    /// `Delete session` on a session whose create never finished: `provisioning`, `archived`,
    /// `closed`, or one a failed purge left marked, never activated, so a finish that activated it
    /// meanwhile refuses the mark.
    UnfinishedCreate,
}

/// The session's row as the purge found it, which its delete's write holds to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PurgedRow {
    /// Marked `purgeRequested`.
    Marked,
    /// No row: a damaged session whose row was never written or is gone.
    Absent,
}

/// What the purge reads before it deletes a file: the session's workflow runs, the payloads its
/// manifests name, the managed folders it holds and its own folders on other volumes.
pub(super) struct PurgeTargets {
    /// The session's workflow runs.
    pub(super) workflow_runs: Vec<(WorkflowRunId, WorkflowDefinitionId, Option<Place>)>,
    /// The payloads the session's manifests name, and those of every version of each chat folder
    /// it is the last holder of.
    pub(super) payload_hashes: Vec<ContentHash>,
    /// The managed folders the session holds, each with whether another chat holds it too.
    pub(super) held_folders: Vec<HeldManagedFolder>,
    /// The session's own folders on other volumes, read before their rows go so each is removed
    /// or owed.
    pub(super) volume_folders: Vec<VolumeFolder>,
}

/// One worktree the session made that its rows may take with them, as the read finds it.
pub(super) struct GoneWorktreeCandidate {
    id: String,
    is_failed: bool,
    fs_root: PathBuf,
    place: Option<Place>,
}

/// A pending move and the filesystem that resolves its target.
pub(super) struct PendingFolder {
    path: PathBuf,
    place: Option<Place>,
}

/// Why a read of the purge failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PurgeReadError {
    /// SQLite refused the read.
    #[error("a read of the purged session's rows failed")]
    Database(#[from] rusqlite::Error),
    /// A stored payload key is no content hash.
    #[error(transparent)]
    ContentHash(#[from] NotAContentHash),
}

/// A session's event rows' first and last sequence, `None` when it has none, and the sessions it is
/// linked to.
pub(super) type RangeAndLinks = (Option<(i64, i64)>, Vec<SessionId>);

/// The mark checks ownership and refuses while a hand-off of a plan the session made has no
/// queue item for its seed, then the mark, which moves the session to `purgeRequested` from one of
/// the states `caller` purges and while the caller's condition holds, one row expected, so a
/// session in any other state, or none, refuses the write.
pub(super) fn mark_statements(session_id: SessionId, caller: PurgeCaller) -> Vec<WriteStatement> {
    let from_states = sql_list_of(
        caller
            .markable_states()
            .iter()
            .map(|state| <&'static str>::from(*state)),
    );
    let condition = caller
        .mark_condition()
        .map_or_else(String::new, |condition| format!(" AND {condition}"));
    vec![
        writable_statement(session_id),
        WriteStatement {
            sql: Cow::Borrowed(HAND_OFF_GUARD_SQL.as_str()),
            bindings: StatementBindings::Named(vec![text_binding(
                "@sessionId",
                session_id.text().as_str(),
            )]),
            expected_row_count: Some(1),
        },
        WriteStatement {
            sql: Cow::Owned(format!("{} ({from_states}){condition}", *MARK_SQL)),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: Some(1),
        },
        request_hand_off_end_statement(session_id),
    ]
}

/// What the purge's files and its receipt need, read once the session is marked. Fails when SQLite
/// refuses a read or a stored value does not read as its type.
pub(super) fn read_purge_targets(
    connection: &Connection,
    session_id: SessionId,
) -> Result<PurgeTargets, PurgeReadError> {
    let session_text = session_id.to_string();
    let session = named_params! { "@sessionId": session_text };
    let workflow_runs = connection
        .prepare_cached(WORKFLOW_RUN_IDS_SQL)?
        .query_map(session, |row| {
            Ok((
                text_column(row, 0, |text| WorkflowRunId::new(&text))?,
                text_column(row, 1, |text| WorkflowDefinitionId::new(&text))?,
                place_column(row, 2)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let held_folders = read_held_managed_folders(connection, session_id)?;
    let last_held_mount_ids = held_folders
        .iter()
        .filter(|folder| !folder.is_held_by_another)
        .map(|folder| folder.repo_mount_id)
        .collect::<Vec<_>>();
    let payload_hashes = connection
        .prepare_cached(PAYLOAD_HASHES_SQL)?
        .query_map(
            named_params! {
                "@sessionId": session_text,
                "@lastHeldMountIds": json_list_value(&last_held_mount_ids),
            },
            |row| row.get::<_, String>(0),
        )?
        .map(|stored| Ok(ContentHash::from_stored(stored?)?))
        .collect::<Result<_, PurgeReadError>>()?;
    Ok(PurgeTargets {
        workflow_runs,
        payload_hashes,
        held_folders,
        volume_folders: volume_folders(connection, session_id)?,
    })
}

/// The session's event rows' first and last sequence, `None` when it has none, and the sessions
/// it is linked to, whose related lists the purge has scored again.
pub(super) fn read_range_and_links(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<RangeAndLinks> {
    let session_text = session_id.to_string();
    let session = named_params! { "@sessionId": session_text };
    let range = connection
        .prepare_cached(EVENT_RANGE_SQL)?
        .query_row(session, |row| {
            Ok(row
                .get::<_, Option<i64>>(0)?
                .zip(row.get::<_, Option<i64>>(1)?))
        })?;
    let linked = connection
        .prepare_cached(LINKED_SESSIONS_SQL)?
        .query_map(session, |row| {
            text_column(row, 0, |text| SessionId::new(&text))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((range, linked))
}

/// The session's worktrees that may go, before their folders are checked, and every folder a
/// pending working-folder move names.
pub(super) fn read_gone_worktree_candidates(
    connection: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<(Vec<GoneWorktreeCandidate>, Vec<PendingFolder>)> {
    let failed = <&'static str>::from(WorktreeState::Failed);
    let candidates = connection
        .prepare_cached(&GONE_WORKTREE_CANDIDATES_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| {
                Ok(GoneWorktreeCandidate {
                    id: row.get(0)?,
                    is_failed: row.get::<_, String>(1)? == failed,
                    fs_root: PathBuf::from(row.get::<_, String>(2)?),
                    place: place_column(row, 3)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    let pending = connection
        .prepare_cached(PENDING_WORKING_FOLDERS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| {
                Ok(PendingFolder {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    place: place_column(row, 1)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok((candidates, pending))
}

/// The candidates whose rows may go: a worktree still on disk is the project's file and keeps its
/// row, which its removal needs, a failed one's attempt included, and so does one a pending move
/// names, the folders compared resolved. Fails when a folder cannot be resolved.
pub(super) async fn gone_worktree_ids(
    git: &GitRunner,
    candidates: Vec<GoneWorktreeCandidate>,
    pending_folders: Vec<PendingFolder>,
) -> std::io::Result<Vec<String>> {
    let mut pending_keys = HashSet::with_capacity(pending_folders.len());
    for folder in &pending_folders {
        if candidates.iter().any(|tree| tree.place == folder.place) {
            pending_keys.insert(folder_key(git, folder.place.as_ref(), &folder.path).await?);
        }
    }
    let mut gone = Vec::new();
    for candidate in candidates {
        let place = candidate.place.as_ref();
        if !pending_keys.is_empty()
            && pending_keys.contains(&folder_key(git, place, &candidate.fs_root).await?)
        {
            continue;
        }
        if candidate.is_failed
            && sidekicks_workspace::wsl::entry_kind(git, place, &candidate.fs_root)
                .await?
                .is_some()
        {
            continue;
        }
        gone.push(candidate.id);
    }
    Ok(gone)
}

/// The one write that deletes every row naming the session, led by its guards: the session's row
/// is still as `row` says, no event of it lies past `last_sequence` (its receipt's range, `None`
/// for a session with no event), and each of `held_folders` is still held as the files stage read
/// it. The workflow runs go first with every row hanging off them, then the rows keyed by the
/// session's runs, then its questions and the queued answers paired with them, then each held
/// folder's versions (the ones the session recorded handed to the folder's earliest surviving
/// holder, or every one deleted for its last holder), then the session's own, its plans, its
/// hand-off row and its workspaces among them, then each held folder's release: the session's own
/// hold, or the mount with every row on it for its last holder, and last one owed row for each of
/// `owed_folders`, the session's folders on volumes that were absent, so each folder stays named
/// by one row or the other.
pub(super) fn session_deletion_statements(
    session_id: SessionId,
    row: PurgedRow,
    last_sequence: Option<i64>,
    workflow_run_ids: &[WorkflowRunId],
    gone_worktree_ids: &[String],
    held_folders: &[HeldManagedFolder],
    owed_folders: &[VolumeFolder],
) -> Vec<WriteStatement> {
    let session_binding = || text_binding("@sessionId", session_id.text().as_str());
    let by_session = |sql: Cow<'static, str>| WriteStatement {
        sql,
        bindings: StatementBindings::Named(vec![session_binding()]),
        expected_row_count: None,
    };
    let mut statements = vec![
        WriteStatement {
            sql: Cow::Borrowed(match row {
                PurgedRow::Marked => MARKED_GUARD_SQL.as_str(),
                PurgedRow::Absent => ABSENT_GUARD_SQL,
            }),
            bindings: StatementBindings::Named(vec![session_binding()]),
            expected_row_count: Some(1),
        },
        WriteStatement {
            sql: Cow::Borrowed(UPPER_BOUND_GUARD_SQL),
            bindings: StatementBindings::Named(vec![
                session_binding(),
                (
                    Cow::Borrowed("@lastSequence"),
                    Value::Integer(last_sequence.unwrap_or(-1)),
                ),
            ]),
            expected_row_count: Some(0),
        },
        WriteStatement {
            sql: Cow::Borrowed(SEED_GUARD.as_str()),
            bindings: StatementBindings::Named(vec![session_binding()]),
            expected_row_count: Some(1),
        },
    ];
    statements.extend(
        held_folders
            .iter()
            .map(|folder| held_managed_folder_guard(folder, session_id)),
    );
    // Recovery can project a previously deleted run as live. Purging that
    // live selection also retires its superseded standalone removal.
    statements.push(WriteStatement {
        sql: Cow::Borrowed(
            "DELETE FROM workflow_run_removals WHERE session_id = ?1
            AND workflow_run_id IN (SELECT value FROM json_each(?2))
            AND EXISTS (SELECT 1 FROM workflow_runs AS run
                JOIN workflow_versions AS version ON version.id = run.workflow_version_id
                WHERE run.id = workflow_run_removals.workflow_run_id AND run.session_id = ?1
                AND version.definition_id = workflow_run_removals.definition_id)",
        ),
        bindings: StatementBindings::Positional(vec![
            Value::Text(session_id.to_string()),
            json_list_value(&workflow_run_ids),
        ]),
        expected_row_count: None,
    });
    statements.push(detach_kept_values_statement(session_id));
    statements.extend(workflow_run_deletion_statements(workflow_run_ids));
    statements.extend(
        RUN_KEYED_DELETES
            .iter()
            .map(|delete| by_session(Cow::Owned(format!("{delete} IN ({SESSION_RUN_IDS_SQL})")))),
    );
    // The questions' rows go as their projection's rebuild clears them.
    statements.extend(QuestionsProjection.clear_statements(&session_id));
    statements.extend(
        held_folders
            .iter()
            .flat_map(|folder| folder_version_statements(folder, session_id)),
    );
    statements.extend(
        DELETES_THROUGH_SESSION_ROW
            .iter()
            .map(|sql| by_session(Cow::Borrowed(*sql))),
    );
    statements.push(remove_empty_groups_of_session_project_statement(
        &session_id,
    ));
    statements.extend(
        DELETES_BEFORE_WORKTREES
            .iter()
            .map(|sql| by_session(Cow::Borrowed(*sql))),
    );
    statements.push(WriteStatement {
        sql: Cow::Borrowed(GONE_WORKTREES_DELETE_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            session_binding(),
            json_list_binding("@worktreeIds", &gone_worktree_ids),
        ]),
        expected_row_count: None,
    });
    statements.push(by_session(Cow::Borrowed(WORKSPACES_DELETE_SQL)));
    statements.extend(
        held_folders
            .iter()
            .flat_map(|folder| held_managed_folder_release_statements(folder, session_id)),
    );
    statements.extend(owed_folders.iter().map(insert_owed_folder_statement));
    statements
}

impl PurgeCaller {
    fn markable_states(self) -> &'static [SessionState] {
        match self {
            Self::UnfinishedCreate => &[
                SessionState::Provisioning,
                SessionState::Archived,
                SessionState::Closed,
                SessionState::PurgeRequested,
            ],
            Self::Retention => &[
                SessionState::Archived,
                SessionState::Closed,
                SessionState::PurgeRequested,
            ],
            Self::DamagedHistory => &[
                SessionState::Active,
                SessionState::Archived,
                SessionState::Closed,
                SessionState::PurgeRequested,
            ],
        }
    }

    // What the mark holds to beside the session's state.
    fn mark_condition(self) -> Option<String> {
        match self {
            Self::UnfinishedCreate => Some(never_activated_sql("@sessionId")),
            Self::Retention | Self::DamagedHistory => None,
        }
    }
}

// What `session_id`'s purge does with `folder`'s versions, under the folder's guard: hands the ones
// it recorded to the earliest surviving holder while another chat holds the folder, or deletes
// every one when it is the last holder.
fn folder_version_statements(
    folder: &HeldManagedFolder,
    session_id: SessionId,
) -> Vec<WriteStatement> {
    let mount_binding = || text_binding("@repoMountId", folder.repo_mount_id.text().as_str());
    if folder.is_held_by_another {
        return vec![WriteStatement {
            sql: Cow::Borrowed(REHOME_FOLDER_VERSIONS_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                mount_binding(),
                text_binding("@sessionId", session_id.text().as_str()),
            ]),
            expected_row_count: None,
        }];
    }
    DELETE_FOLDER_VERSIONS_SQL
        .into_iter()
        .map(|sql| WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![mount_binding()]),
            expected_row_count: None,
        })
        .collect()
}
