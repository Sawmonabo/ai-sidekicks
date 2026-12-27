//! The workflow tables, which the daemon's schema runs with the rest. Every closed set a column
//! holds is written from its enum.
//!
//! The versions and the gate answers never change once written. A definition's row is current
//! state that changes in place: its settings outside the hash, and its current body on a save. The
//! runs and the steps are projections the event log can rebuild. The triggers, webhook tokens,
//! node state and secrets are truth that changes: no event history can say what this machine is
//! armed to do next or which secrets it holds, so the row is the truth and any in-process timer is
//! a cache over it, re-armed from the row at start. The form drafts and the builder drafts are
//! durable state with no timer: what the person has typed but not saved is in no event, so the row
//! holds it.

use std::sync::LazyLock;

use sidekicks_contracts::approval::ApprovalDecision;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::workflow::definition::builder::{
    WorkflowBackgroundBrowser, WorkflowWebhookFireOutcome,
};
use sidekicks_contracts::workflow::run::gate_resolution::{
    WorkflowGateApprovalCategory, WorkflowGateKind,
};
use sidekicks_contracts::workflow::run::status::{
    WorkflowRunStatus, WorkflowStepStatus, WorkflowWaitCause,
};
use sidekicks_contracts::workflow::run::step::events::WorkflowPhaseCancellationReason;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunMode;
use sidekicks_contracts::workflow::secret::WorkflowSecretScope;
use sidekicks_store::database::schema::{SchemaPart, SchemaParts};
use sidekicks_store::database::sql_list::{sql_list_of, sql_list_of_every};

use crate::runs::record::GOING_RUN_STATUSES_SQL;
use crate::triggers::QueuedStarts;

/// The workflow part of the daemon's schema: the definitions, versions, runs, owed removals,
/// payloads a start stored before its run's row, the gate answers, the form drafts, the steps, the
/// triggers, the webhook tokens, the node state, the secrets' records and the builder drafts, in
/// foreign-key order.
pub(crate) static WORKFLOW_SCHEMA_SQL: LazyLock<String> = LazyLock::new(workflow_schema_sql);

/// The workspaces' list, whose run execution contexts a run's deletion clears, and the workflow
/// part.
pub fn schema_parts() -> SchemaParts {
    sidekicks_workspace::git::worktree::schema::schema_parts()
        .with_part(SchemaPart::new("workflow", WORKFLOW_SCHEMA_SQL.as_str()))
}

fn workflow_schema_sql() -> String {
    let held_keys = QueuedStarts::Held.keys();
    let deferred_keys = QueuedStarts::Deferred.keys();
    let permission_levels = sql_list_of_every::<PermissionLevel>();
    let yolo = <&'static str>::from(PermissionLevel::Yolo);
    let background_browsers = sql_list_of_every::<WorkflowBackgroundBrowser>();
    let settings_default = <&'static str>::from(WorkflowBackgroundBrowser::SettingsDefault);
    let webhook_fire_outcomes = sql_list_of_every::<WorkflowWebhookFireOutcome>();
    let run_statuses = sql_list_of_every::<WorkflowRunStatus>();
    let new_run = <&'static str>::from(WorkflowRunStatus::New);
    let waiting_run = <&'static str>::from(WorkflowRunStatus::Waiting);
    let going_run_statuses = &*GOING_RUN_STATUSES_SQL;
    let run_modes = sql_list_of_every::<WorkflowRunMode>();
    let retry_mode = <&'static str>::from(WorkflowRunMode::Retry);
    let gate_kinds = sql_list_of_every::<WorkflowGateKind>();
    let human_approval = <&'static str>::from(WorkflowGateKind::HumanApproval);
    let approval_categories = sql_list_of_every::<WorkflowGateApprovalCategory>();
    let approval_decisions = sql_list_of_every::<ApprovalDecision>();
    let step_statuses = sql_list_of_every::<WorkflowStepStatus>();
    let pending = <&'static str>::from(WorkflowStepStatus::Pending);
    let waiting = <&'static str>::from(WorkflowStepStatus::Waiting);
    let failed = <&'static str>::from(WorkflowStepStatus::Failed);
    let skipped = <&'static str>::from(WorkflowStepStatus::Skipped);
    let canceled = <&'static str>::from(WorkflowStepStatus::Canceled);
    let cancellation_reasons = sql_list_of_every::<WorkflowPhaseCancellationReason>();
    let wait_causes = sql_list_of_every::<WorkflowWaitCause>();
    let account = <&'static str>::from(WorkflowWaitCause::Account);
    let chain = <&'static str>::from(WorkflowWaitCause::Chain);
    let timer = <&'static str>::from(WorkflowWaitCause::Timer);
    let person_wait_causes = sql_list_of(
        [
            WorkflowWaitCause::Approval,
            WorkflowWaitCause::Form,
            WorkflowWaitCause::Reply,
        ]
        .map(<&'static str>::from),
    );
    let secret_scopes = sql_list_of_every::<WorkflowSecretScope>();
    let shared = <&'static str>::from(WorkflowSecretScope::Shared);
    format!(
        "
-- ---------------------------------------------------------------------------
-- workflow_definitions: one row per workflow in the one library.
-- ---------------------------------------------------------------------------
-- The layout, tags, permission level, background browser, provider and pinned
-- data sit outside the content hash, so changing any of them mints no version.
CREATE TABLE workflow_definitions (
  id                   TEXT PRIMARY KEY,
  -- The session created for runs started outside a chat, cleared when the session is purged.
  session_id           TEXT,
  name                 TEXT NOT NULL,                -- as the person cased it
  -- The full-Unicode case fold of name, written on every insert and rename.
  name_folded          TEXT NOT NULL,
  content_hash         TEXT NOT NULL,                -- BLAKE3 over the canonical hashed body
  -- The document's own schemaVersion, verbatim; text so a later '2.1' round-trips.
  schema_version       TEXT NOT NULL
                       CHECK(schema_version GLOB '[0-9]*'),
  definition_body      TEXT NOT NULL,                -- JSON: the canonical document body
  -- JSON: a position per node, an optional viewport and the sticky notes. NULL
  -- opens laid out deterministically, left to right.
  layout_json          TEXT,
  -- Matched ignoring case, nested with '/', no spaces.
  tags                 TEXT NOT NULL DEFAULT '[]'
                       CHECK(json_valid(tags) AND json_type(tags) = 'array'),
  -- Every run of the workflow uses this level; a live run takes a change from
  -- its next step.
  permission_level     TEXT NOT NULL DEFAULT '{yolo}'
                       CHECK(permission_level IN ({permission_levels})),
  -- Every later run of the workflow uses this browser; a live run keeps the
  -- browser it started with.
  background_browser   TEXT NOT NULL DEFAULT '{settings_default}'
                       CHECK(background_browser IN ({background_browsers})),
  -- The provider whose sandbox and shell the workflow's command steps run in;
  -- NULL until one is chosen. A run reads it when it starts.
  provider             TEXT,
  -- JSON object of node id to a pinned item array; NULL when nothing is pinned.
  pin_data_json        TEXT
                       CHECK(pin_data_json IS NULL
                         OR (json_valid(pin_data_json) AND json_type(pin_data_json) = 'object')),
  -- The saved webhook's latest call, including refusals before a token exists.
  -- A queued call keeps its original fire time. Its outcome can change on release
  -- only while it is the latest call. Removing the trigger clears both fields.
  webhook_last_fire_at       TEXT,
  webhook_last_fire_outcome  TEXT
                             CHECK(webhook_last_fire_outcome IS NULL
                               OR webhook_last_fire_outcome IN ({webhook_fire_outcomes})),
  created_at           TEXT NOT NULL,
  created_by           TEXT,                         -- the device the save came from
  -- The last change to this row: a save, a rename, or a write outside the hash.
  updated_at           TEXT NOT NULL,
  -- The soft delete: the workflow's runs keep their pinned versions. NULL while
  -- it is in the library.
  deleted_at           TEXT,
  CHECK((webhook_last_fire_at IS NULL) = (webhook_last_fire_outcome IS NULL))
) STRICT;

-- A name names one workflow among those not deleted, ignoring case; a deleted
-- workflow's name can be used again.
CREATE UNIQUE INDEX idx_workflow_definitions_session
  ON workflow_definitions(session_id) WHERE session_id IS NOT NULL;
CREATE UNIQUE INDEX idx_workflow_definitions_name_folded
  ON workflow_definitions(name_folded) WHERE deleted_at IS NULL;
CREATE INDEX idx_workflow_definitions_content_hash ON workflow_definitions(content_hash);

-- ---------------------------------------------------------------------------
-- workflow_versions: each saved version, immutable once written.
-- ---------------------------------------------------------------------------
CREATE TABLE workflow_versions (
  id                   TEXT PRIMARY KEY,
  definition_id        TEXT NOT NULL REFERENCES workflow_definitions(id),
  version_number       INTEGER NOT NULL,             -- monotonic per definition
  parent_version_id    TEXT REFERENCES workflow_versions(id), -- NULL at version 1
  parent_content_hash  TEXT,                         -- NULL at version 1
  content_hash         TEXT NOT NULL,
  -- The version's own schemaVersion, verbatim; the body holds only the hashed members.
  schema_version       TEXT NOT NULL
                       CHECK(schema_version GLOB '[0-9]*'),
  -- JSON: this version's canonical hashed body, the preimage of content_hash, so a
  -- read or an export reproduces its bytes.
  definition_body      TEXT NOT NULL,
  -- JSON: this version's layout, outside the hash, so an export of any version
  -- reproduces the file it was written as.
  layout_json          TEXT,
  author_note          TEXT,
  created_at           TEXT NOT NULL,
  created_by           TEXT,                         -- the device the save came from
  -- The person or the saving agent's id and name, independent of session retention.
  saved_by_json        TEXT NOT NULL
                       CHECK(json_valid(saved_by_json) AND json_type(saved_by_json) = 'object'),
  -- JSON object of full-tier Code node id to the package lock written when this
  -- version was saved; '{{}}' where the version locks none.
  code_locks_json      TEXT NOT NULL DEFAULT '{{}}'
                       CHECK(json_valid(code_locks_json) AND json_type(code_locks_json) = 'object'),
  -- Two versions may hold the same bytes: Restore saves an older version again as the newest.
  UNIQUE(definition_id, version_number)
) STRICT;

CREATE INDEX idx_workflow_versions_definition
  ON workflow_versions(definition_id, version_number DESC);
CREATE INDEX idx_workflow_versions_parent ON workflow_versions(parent_version_id)
  WHERE parent_version_id IS NOT NULL;

-- ---------------------------------------------------------------------------
-- workflow_runs: one row per run, kept until the person deletes it or its
-- session.
-- ---------------------------------------------------------------------------
-- A chain is the runs that runs start. Every row names its chain's first run;
-- the first run's row counts the runs the chain has started and records the
-- answer to the chain's question.
CREATE TABLE workflow_runs (
  id                        TEXT PRIMARY KEY,
  workflow_version_id       TEXT NOT NULL REFERENCES workflow_versions(id),
  -- The asking chat's session, or the workflow's own for a run no chat asked for.
  session_id                TEXT NOT NULL,
  -- The workflow's provider as the run started, which a restart reads; NULL when the workflow
  -- named none.
  provider                  TEXT,
  sandbox_background_browser INTEGER NOT NULL DEFAULT 0 CHECK(sandbox_background_browser IN (0, 1)),
  status                    TEXT NOT NULL DEFAULT '{new_run}'
                            CHECK(status IN ({run_statuses})),
  mode                      TEXT NOT NULL
                            CHECK(mode IN ({run_modes})),
  -- JSON: which trigger node started the run and with what.
  trigger_json              TEXT NOT NULL DEFAULT '{{}}'
                            CHECK(json_valid(trigger_json)),
  -- JSON: the node a node run targets and what it covers; NULL on a whole run.
  node_run_json             TEXT
                            CHECK(node_run_json IS NULL OR json_valid(node_run_json)),
  -- The step that started this child, including the attempt and execution.
  parent_step_json          TEXT
                            CHECK(parent_step_json IS NULL OR json_valid(parent_step_json)),
  -- The run whose private folder this run uses. Finished children can outlive that record.
  folder_run_id             TEXT,
  -- A chat's managed mount is held until purge, even after the chat becomes a project.
  chat_mount_id             TEXT CHECK(chat_mount_id IS NULL OR folder_run_id IS NULL),
  -- A retry's predecessor. The start event's retriedMode preserves the original trigger
  -- and posting behavior. If absent, follow retained predecessors in the same session.
  -- NULL on other runs. Run ids are event-sourced, so no foreign key.
  retried_run_id            TEXT
                            CHECK((mode = '{retry_mode}') = (retried_run_id IS NOT NULL)),
  -- JSON: who or what started the run.
  started_by                TEXT NOT NULL
                            CHECK(json_valid(started_by)),
  -- When the request, fire or call that asked for the run started it: its
  -- workflow.run.started. A run reads '{new_run}' from then until the engine
  -- admits it.
  started_at                TEXT NOT NULL,
  finished_at               TEXT,
  -- JSON: the run's typed error; NULL unless it failed, was canceled or crashed.
  error_json                TEXT
                            CHECK(error_json IS NULL OR json_valid(error_json)),
  -- The run's one summary line, which a Write a summary step writes on the run;
  -- NULL until one does.
  summary                   TEXT,
  chain_root_run_id         TEXT NOT NULL,           -- the run's own id on a first run
  chain_from_error          INTEGER NOT NULL DEFAULT 0 -- 1 when an error trigger joined
                            CHECK(chain_from_error IN (0, 1)),
  -- First run only: the runs the chain has started, this one included,
  -- incremented in the transaction that creates each run.
  chain_run_count           INTEGER,
  -- First run only: 1 once the person answered Keep going.
  chain_kept_going          INTEGER
                            CHECK(chain_kept_going IS NULL OR chain_kept_going IN (0, 1)),
  -- The run's Keep mark: deleting old runs leaves a kept run.
  kept                      INTEGER NOT NULL DEFAULT 0
                            CHECK(kept IN (0, 1)),
  -- Set while the run waits only on people, from its workflow.run.waiting; the
  -- statement that moves the run off '{waiting_run}' clears it.
  person_wait_since         TEXT,
  -- The milliseconds the run has waited on people, added to as each such wait
  -- ends; the run cap does not count them.
  person_wait_ms            INTEGER NOT NULL DEFAULT 0
                            CHECK(person_wait_ms >= 0),
  CHECK((chain_root_run_id = id) = (chain_run_count IS NOT NULL)),
  CHECK((chain_run_count IS NULL) = (chain_kept_going IS NULL)),
  CHECK(person_wait_since IS NULL OR status = '{waiting_run}')
) STRICT;

-- Deleting old runs pages in session order, each page seeking past the last one's final run.
CREATE UNIQUE INDEX idx_workflow_runs_parent_step ON workflow_runs(
  json_extract(parent_step_json, '$.workflowRunId'),
  json_extract(parent_step_json, '$.nodeId'),
  json_extract(parent_step_json, '$.attempt'),
  json_extract(parent_step_json, '$.executionIndex')
) WHERE parent_step_json IS NOT NULL;
CREATE INDEX idx_workflow_runs_session ON workflow_runs(session_id, id);
CREATE INDEX idx_workflow_runs_status ON workflow_runs(status)
  WHERE status IN ({going_run_statuses});
-- Stop them all cancels every run of the chain still going.
CREATE INDEX idx_workflow_runs_chain ON workflow_runs(chain_root_run_id);
CREATE INDEX idx_workflow_runs_folder ON workflow_runs(folder_run_id)
  WHERE folder_run_id IS NOT NULL AND finished_at IS NULL;
CREATE INDEX idx_workflow_runs_version ON workflow_runs(workflow_version_id);
-- The runs list pages newest first by start, ties broken by id.
CREATE INDEX idx_workflow_runs_started ON workflow_runs(started_at, id);
-- The engine's deadline clock reads every unfinished run's cap, a park among them.
CREATE INDEX idx_workflow_runs_unfinished ON workflow_runs(started_at)
  WHERE finished_at IS NULL;
-- The restart reads a session's unfinished runs alone, oldest first.
CREATE INDEX idx_workflow_runs_session_unfinished ON workflow_runs(session_id, started_at, id)
  WHERE finished_at IS NULL;

-- A standalone delete records both disks before removing the run. Cleanup can
-- outlive the session. Replay never creates or changes this record.
CREATE TABLE workflow_run_removals (
  workflow_run_id TEXT PRIMARY KEY,
  session_id      TEXT NOT NULL,
  definition_id   TEXT NOT NULL,
  storage         TEXT NOT NULL CHECK(json_valid(storage) AND json_type(storage) = 'object')
) STRICT;

-- The host registers each guest install before the installer may write. A partial
-- install needs the same cleanup as a complete one. Forget the location only after
-- the distribution confirms removal of that retired version.
CREATE TABLE workflow_package_installations (
  version_id TEXT NOT NULL REFERENCES workflow_versions(id),
  distro     TEXT NOT NULL,
  PRIMARY KEY(version_id, distro)
) STRICT;
CREATE INDEX idx_workflow_package_distro ON workflow_package_installations(distro, version_id);

-- A committed library edit leaves the exact work to finish after a failure or restart.
-- NULL artifact_id asks for pruning against the current version and unfinished runs.
CREATE TABLE workflow_definition_removals (
  position       INTEGER PRIMARY KEY AUTOINCREMENT,
  definition_id  TEXT NOT NULL REFERENCES workflow_definitions(id),
  artifact_id    TEXT,
  kept_by_run_id TEXT,
  CHECK((artifact_id IS NULL) = (kept_by_run_id IS NULL))
) STRICT;
CREATE UNIQUE INDEX idx_workflow_definition_prune ON workflow_definition_removals(definition_id)
  WHERE artifact_id IS NULL;

-- ---------------------------------------------------------------------------
-- A successful start records its answer in the same transaction as the run. Reconnecting
-- replays the original answer even if the run has since ended or been deleted. A session
-- purge erases its receipts. No request input is stored here.
-- ---------------------------------------------------------------------------
CREATE TABLE workflow_run_receipts (
  client_idempotency_key TEXT PRIMARY KEY,
  request_hash           TEXT NOT NULL,
  session_id             TEXT NOT NULL,
  workflow_run_id        TEXT NOT NULL UNIQUE,
  source_workflow_run_id TEXT,
  response_json          TEXT NOT NULL CHECK(json_valid(response_json))
) STRICT;
CREATE INDEX idx_workflow_run_receipts_session ON workflow_run_receipts(session_id);

-- A workflow session can hold many runs. Read the agent receipts of just the requested run.
CREATE INDEX idx_session_events_workflow_agents
  ON session_events(session_id, json_extract(payload, '$.workflow.step.workflowRunId'))
  WHERE type = 'agent.run.queued' AND json_extract(payload, '$.workflow.step.workflowRunId') IS NOT NULL;

-- A new session opened to fix a failed step. Its link survives a rebuild of
-- either session's projections and goes with the run or the fix session.
CREATE TABLE workflow_fix_sessions (
  workflow_run_id TEXT PRIMARY KEY,
  session_id      TEXT NOT NULL UNIQUE,
  execution_index INTEGER NOT NULL
) STRICT;

-- ---------------------------------------------------------------------------
-- workflow_payload_reservations: each artifact id a run reserves before it
-- stores a payload under it, ahead of the write that names the payload: a
-- start's, before its run's row, and a turn's, before the turn's write. A
-- start's run write deletes the run's rows and a turn's write those of its
-- ids, but an artifact's that may be stored and that no row names; a start or
-- turn whose write never lands deletes each payload with its row, keeping the
-- row of one that will not delete. A row left is what a stop cut or a cleanup
-- could not finish, which the restart deletes once its run is not under way.
-- Run ids are event-sourced, so no foreign key.
-- ---------------------------------------------------------------------------
CREATE TABLE workflow_payload_reservations (
  artifact_id               TEXT PRIMARY KEY,
  session_id                TEXT NOT NULL,
  workflow_run_id           TEXT NOT NULL
) STRICT;

CREATE INDEX idx_workflow_payload_reservations_session
  ON workflow_payload_reservations(session_id);
CREATE INDEX idx_workflow_payload_reservations_run
  ON workflow_payload_reservations(workflow_run_id);

-- ---------------------------------------------------------------------------
-- workflow_gate_resolutions: every answer to an approval node or a chain's
-- question, append-only.
-- ---------------------------------------------------------------------------
-- Rows are never updated; they are removed only with their run. Each row's id is
-- the gateResolutionId the session's workflow.gate.resolved event carries.
CREATE TABLE workflow_gate_resolutions (
  id                         TEXT PRIMARY KEY,
  workflow_run_id            TEXT NOT NULL REFERENCES workflow_runs(id),
  sequence                   INTEGER NOT NULL,       -- per run, from 1
  -- The approval node answered; NULL for a chain's question, which belongs to
  -- the run.
  node_id                    TEXT,
  gate_kind                  TEXT NOT NULL
                             CHECK(gate_kind IN ({gate_kinds})),
  -- Mirrors approval_requests.category where one applies.
  approval_category          TEXT
                             CHECK(approval_category IS NULL
                               OR approval_category IN ({approval_categories})),
  approval_request_id        TEXT NOT NULL,
  outcome                    TEXT NOT NULL
                             CHECK(outcome IN ({approval_decisions})),
  device_id                  TEXT NOT NULL,          -- the answering device
  resolved_at                TEXT NOT NULL,
  -- JSON: scope, resource, reason text.
  decision_context           TEXT NOT NULL DEFAULT '{{}}',
  UNIQUE(workflow_run_id, sequence),
  CHECK((gate_kind = '{human_approval}') = (node_id IS NOT NULL))
) STRICT;

CREATE INDEX idx_gate_resolutions_node ON workflow_gate_resolutions(workflow_run_id, node_id)
  WHERE node_id IS NOT NULL;
CREATE INDEX idx_gate_resolutions_approval ON workflow_gate_resolutions(approval_request_id);

-- ---------------------------------------------------------------------------
-- human_phase_form_state: a form step's draft, held by the daemon so a
-- half-filled form is restored from here and never from window storage.
-- ---------------------------------------------------------------------------
CREATE TABLE human_phase_form_state (
  id                      TEXT PRIMARY KEY,
  workflow_run_id         TEXT NOT NULL REFERENCES workflow_runs(id),
  node_id                 TEXT NOT NULL,           -- the form node in the run's pinned version
  draft_json              TEXT NOT NULL DEFAULT '{{}}', -- JSON: the field values so far
  draft_paths_json        TEXT,                  -- JSON: folders picked so far, by field
  -- Bumped by each autosave; the optimistic-concurrency token.
  draft_version           INTEGER NOT NULL DEFAULT 1,
  submitted               INTEGER NOT NULL DEFAULT 0
                          CHECK(submitted IN (0, 1)),
  created_at              TEXT NOT NULL,
  updated_at              TEXT NOT NULL,
  UNIQUE(workflow_run_id, node_id)
) STRICT;

CREATE INDEX idx_human_phase_form_state_step ON human_phase_form_state(workflow_run_id, node_id)
  WHERE submitted = 0;

-- ---------------------------------------------------------------------------
-- workflow_steps: one row per step attempt, a projection over the events the
-- run, approval and form pipelines emit.
-- ---------------------------------------------------------------------------
-- Every column can be rebuilt from the log, wait_deadline_at from the event
-- that suspends the step; the deadline timer is a cache over that column,
-- re-armed from the row when the daemon starts.
CREATE TABLE workflow_steps (
  workflow_run_id   TEXT NOT NULL REFERENCES workflow_runs(id),
  -- The pin when this execution was readied never changes. A repair retires earlier
  -- executions that it did not keep, leaving them readable in the run's history.
  workflow_version_id TEXT NOT NULL REFERENCES workflow_versions(id),
  is_active         INTEGER NOT NULL DEFAULT 1 CHECK(is_active IN (0, 1)),
  node_id           TEXT NOT NULL,                 -- the node in the pinned version
  attempt           INTEGER NOT NULL,              -- from 1; a retry of the node at one point
  -- Per run, a total order: what happened when, whatever the graph's shape.
  execution_index   INTEGER NOT NULL,
  -- JSON array, one entry per input slot: the edge that fed it and which run of
  -- the source produced it, or null where nothing fed it.
  source_json       TEXT NOT NULL DEFAULT '[]'
                    CHECK(json_valid(source_json) AND json_type(source_json) = 'array'),
  -- A step waiting for memory is held by the memory gate before it starts; a
  -- canceled step was running or waiting when its run ended failed or canceled.
  status            TEXT NOT NULL
                    CHECK(status IN ({step_statuses})),
  -- What a waiting step waits on: a person, its chain's question or a spent
  -- provider account.
  wait_cause        TEXT
                    CHECK(wait_cause IS NULL OR wait_cause IN ({wait_causes})),
  -- When a timer or a step parked on a spent account resumes. NULL where nothing is
  -- armed, which reads as awaiting resume.
  resume_at         TEXT,
  -- The spent account an account wait groups under, so every run waiting on
  -- one account is one attention entry.
  wait_account_id   TEXT,
  -- When a step waiting on a person gives up; set only where its Timeout is.
  wait_deadline_at  TEXT,
  -- When the step started waiting; set exactly while it waits. The attention list's
  -- waiting-since and its oldest-first order read it.
  wait_started_at   TEXT,
  -- The wait a person's answer names, set exactly while a person wait holds the
  -- step, so an answer finds its run and step after a restart.
  wait_id           TEXT,
  started_at        TEXT NOT NULL,
  finished_at       TEXT,                          -- NULL until the step settles
  -- JSON payload refs: inline items under the 64 KiB bound, an artifact
  -- reference above it, so a run read stays bounded.
  input_ref         TEXT NOT NULL
                    CHECK(json_valid(input_ref)),
  output_ref        TEXT NOT NULL
                    CHECK(json_valid(output_ref)),
  log_ref           TEXT NOT NULL
                    CHECK(json_valid(log_ref)),
  run_variables_ref TEXT
                    CHECK(run_variables_ref IS NULL OR json_valid(run_variables_ref)),
  -- The content hash of the pinned items a step gave in place of running, from its
  -- workflow.step.started; on a reused skip, the hash its source step recorded, from its
  -- workflow.step.skipped; NULL on a step that gave no pin.
  pin_hash          TEXT
                    CHECK(pin_hash IS NULL OR status <> '{pending}'),
  -- JSON: the step a partial run reused in this skip's place and the version its run executed,
  -- as its workflow.step.skipped names them; NULL on every other step.
  reused_from_json  TEXT
                    CHECK(reused_from_json IS NULL
                      OR (status = '{skipped}' AND json_valid(reused_from_json))),
  -- JSON array: how many items each main output holds, in output order, so the one joined
  -- list output_ref stores splits back into one list per output handle.
  output_item_counts_json TEXT NOT NULL DEFAULT '[]'
                    CHECK(json_valid(output_item_counts_json)
                      AND json_type(output_item_counts_json) = 'array'),
  -- Costs come from the original usage events and the first committed price for each.
  -- JSON: the typed step error; NULL on every status but failed.
  error_json        TEXT
                    CHECK(error_json IS NULL OR json_valid(error_json)),
  -- The exit of the command or program that failed this step.
  process_exit_json TEXT
                    CHECK(process_exit_json IS NULL OR json_valid(process_exit_json)),
  -- JSON array of non-fatal hints; NULL where the step attached none.
  advisories_json   TEXT
                    CHECK(advisories_json IS NULL
                      OR (json_valid(advisories_json) AND json_type(advisories_json) = 'array')),
  -- An agent step whose account cannot run its run's level: the level it ran
  -- at in its place, from its workflow.step.started. NULL on every other step.
  permission_level  TEXT
                    CHECK(permission_level IS NULL OR permission_level IN ({permission_levels})),
  -- The decision instant also identifies a decline with no words.
  declined_at       TEXT,
  -- The words typed with the Decline on a command step's own approval card that
  -- failed it, from its workflow.step.failed. NULL on every other step and on a
  -- bare decline.
  decline_reason    TEXT,
  -- Why a canceled step was canceled, from its workflow.step.canceled: a sibling's failure, the
  -- run's cancel or a first-to-arrive merge's win. NULL on every other step and on a cancel with
  -- no recorded cause.
  cancellation_reason TEXT
                    CHECK(cancellation_reason IS NULL
                      OR (status = '{canceled}'
                        AND cancellation_reason IN ({cancellation_reasons}))),
  -- The milliseconds the memory gate held the step, summed over its holds.
  total_memory_wait_ms INTEGER NOT NULL DEFAULT 0
                    CHECK(total_memory_wait_ms >= 0),
  -- The whole step key; it also serves a lookup by run and node.
  PRIMARY KEY (workflow_run_id, node_id, attempt, execution_index),
  UNIQUE(workflow_run_id, execution_index),
  CHECK((status = '{waiting}') = (wait_cause IS NOT NULL)),
  -- The live wait state clears in the same statement that moves the step out of
  -- waiting.
  CHECK((status = '{waiting}') = (wait_started_at IS NOT NULL)),
  CHECK(status = '{waiting}'
    OR (resume_at IS NULL AND wait_account_id IS NULL AND wait_deadline_at IS NULL)),
  CHECK(wait_cause = '{account}' OR wait_account_id IS NULL),
  CHECK(wait_cause IN ('{account}', '{timer}') OR resume_at IS NULL),
  CHECK(wait_cause <> '{timer}' OR resume_at IS NOT NULL),
  CHECK(wait_deadline_at IS NULL OR wait_cause IN ({person_wait_causes})),
  CHECK((wait_id IS NOT NULL)
    = (status = '{waiting}' AND wait_cause IN ({person_wait_causes}))),
  CHECK(decline_reason IS NULL OR status = '{failed}')
) STRICT;

CREATE INDEX idx_workflow_steps_chain ON workflow_steps(workflow_run_id)
  WHERE wait_cause = '{chain}' AND status = '{waiting}';
CREATE INDEX idx_workflow_steps_resume ON workflow_steps(resume_at)
  WHERE resume_at IS NOT NULL;
CREATE INDEX idx_workflow_steps_wait_deadline ON workflow_steps(wait_deadline_at)
  WHERE wait_deadline_at IS NOT NULL;
CREATE INDEX idx_workflow_steps_wait_account ON workflow_steps(wait_account_id)
  WHERE wait_account_id IS NOT NULL;
CREATE UNIQUE INDEX idx_workflow_steps_wait_id ON workflow_steps(wait_id)
  WHERE wait_id IS NOT NULL;
-- A partial run's plan reads each node's newest settled step, newest end first.
CREATE INDEX idx_workflow_steps_node_finished ON workflow_steps(node_id, finished_at);

-- Main items have numeric slots. A connected call reserves a distinct slot with
-- its request digest. A missing answer never proves that nothing ran.
-- An MCP call commits its answer with its command receipt. Keep it only until the step
-- commits an output or failure, so a restart can recover every earlier item in order.
CREATE TABLE workflow_tool_results (
  workflow_run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
  execution_index INTEGER NOT NULL,
  slot            TEXT NOT NULL,
  request_digest  TEXT,
  result_json     TEXT CHECK(result_json IS NULL OR json_valid(result_json)),
  PRIMARY KEY(workflow_run_id, execution_index, slot),
  CHECK(request_digest IS NOT NULL OR result_json IS NOT NULL)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER clear_workflow_tool_results AFTER UPDATE OF finished_at ON workflow_steps
WHEN NEW.finished_at IS NOT NULL BEGIN
  DELETE FROM workflow_tool_results
  WHERE workflow_run_id = NEW.workflow_run_id AND execution_index = NEW.execution_index;
END;

-- The files a step wrote between two review points. A rebuild replaces the run's rows,
-- so the run's deletion removes its marks explicitly.
CREATE TABLE workflow_step_files (
  workflow_run_id     TEXT NOT NULL,
  workflow_version_id TEXT NOT NULL REFERENCES workflow_versions(id),
  node_id             TEXT NOT NULL,
  changed_at          TEXT NOT NULL,
  path                TEXT NOT NULL,
  PRIMARY KEY(workflow_run_id, path, changed_at)
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------
-- workflow_triggers: one row per armed trigger.
-- ---------------------------------------------------------------------------
CREATE TABLE workflow_triggers (
  definition_id     TEXT NOT NULL REFERENCES workflow_definitions(id),
  node_id           TEXT NOT NULL,                 -- the trigger node
  -- The trigger node's kind. No CHECK: the node catalog owns the list.
  kind              TEXT NOT NULL,
  -- Over the trigger's own params, so a save that did not touch it re-arms nothing.
  config_hash       TEXT NOT NULL,
  -- NULL where the kind has no schedule, or while disarmed.
  next_fire_at      TEXT,
  last_fire_at      TEXT,                          -- NULL until it first fires
  -- The last outage decision, including a skip that made no run.
  last_missed_fire_json TEXT CHECK(last_missed_fire_json IS NULL OR json_valid(last_missed_fire_json)),
  -- Only the next delivery can carry that decision. Disarming drops the delivery.
  missed_fire_pending INTEGER NOT NULL DEFAULT 0 CHECK(missed_fire_pending IN (0, 1)),
  -- A skipped occurrence and the start of the run it overlapped.
  last_skipped_at   TEXT,
  running_since     TEXT,
  -- A workflow is enabled as a whole: enabling arms every trigger it declares.
  enabled           INTEGER NOT NULL DEFAULT 0
                    CHECK(enabled IN (0, 1)),
  PRIMARY KEY (definition_id, node_id),
  CHECK((last_skipped_at IS NULL) = (running_since IS NULL))
) STRICT;

-- The arming sweep's only scan.
CREATE INDEX idx_workflow_triggers_due ON workflow_triggers(next_fire_at)
  WHERE enabled = 1 AND next_fire_at IS NOT NULL;

-- ---------------------------------------------------------------------------
-- workflow_webhook_tokens: one row per saved webhook that has a token.
-- ---------------------------------------------------------------------------
-- Only the hash can verify the bearer. The generation identifies the token for rotation.
CREATE TABLE workflow_webhook_tokens (
  definition_id     TEXT PRIMARY KEY REFERENCES workflow_definitions(id),
  generation_id     TEXT NOT NULL,
  token_hash        TEXT NOT NULL,
  created_at        TEXT NOT NULL,
  last_used_at      TEXT                           -- NULL until this token authenticates a call
) STRICT;

-- A delivery key identifies one accepted call across reconnects and service restarts.
-- Keep the original acknowledgment even after its run is deleted. A retry of an
-- on-finish call can then report a gone result without starting the work again.
CREATE TABLE workflow_webhook_receipts (
  definition_id       TEXT NOT NULL REFERENCES workflow_definitions(id),
  delivery_key        TEXT NOT NULL,
  generation_id       TEXT NOT NULL,
  workflow_version_id TEXT NOT NULL REFERENCES workflow_versions(id),
  scheduled_at        TEXT NOT NULL,
  body_hash           TEXT NOT NULL,
  reply_json          TEXT NOT NULL CHECK(json_valid(reply_json)),
  PRIMARY KEY (definition_id, delivery_key)
) STRICT;

-- ---------------------------------------------------------------------------
-- workflow_node_state: the key-value store per workflow and node.
-- ---------------------------------------------------------------------------
-- Trigger cursors live here and never on the document, so a fire changes no
-- content hash. It also holds the values a Keep for later runs step keeps, which
-- belong to the workflow rather than to a version.
-- Both the overlap slot and paused starts store the version and original occurrence.
CREATE TABLE workflow_node_state (
  definition_id     TEXT NOT NULL REFERENCES workflow_definitions(id),
  -- '' for a kept value, which belongs to the workflow rather than to one node.
  node_id           TEXT NOT NULL,
  key               TEXT NOT NULL,                 -- a cursor's key, or a kept value's name
  value_json        TEXT NOT NULL
                    CHECK(json_valid(value_json)),
  -- The payload artifact a kept value above the inline cap is kept in, whose reference
  -- value_json then holds; NULL for a value kept inline and for trigger cursor state.
  artifact_id       TEXT,
  kept_revision_id  TEXT,                        -- fresh for each write of a kept value
  kept_by_run_id    TEXT,                          -- NULL for trigger cursor state
  updated_at        TEXT NOT NULL,
  PRIMARY KEY (definition_id, node_id, key),
  CHECK((kept_revision_id IS NULL) = (kept_by_run_id IS NULL)),
  CHECK(kept_by_run_id IS NULL OR node_id = ''),
  CHECK(artifact_id IS NULL OR kept_by_run_id IS NOT NULL)
) STRICT;
CREATE INDEX idx_workflow_node_state_artifact ON workflow_node_state(artifact_id)
  WHERE artifact_id IS NOT NULL;
CREATE UNIQUE INDEX idx_workflow_node_state_start ON workflow_node_state(key)
  WHERE node_id <> '' AND key GLOB 'start:*';
CREATE INDEX idx_workflow_node_state_chain
  ON workflow_node_state(json_extract(value_json, '$.chain.chainRootRunId'))
  WHERE node_id <> '' AND {held_keys};
CREATE INDEX idx_workflow_node_state_deferred_chain
  ON workflow_node_state(json_extract(value_json, '$.chain.chainRootRunId'))
  WHERE node_id <> '' AND {deferred_keys};

-- ---------------------------------------------------------------------------
-- workflow_secrets: one row per workflow secret, never its value.
-- ---------------------------------------------------------------------------
-- The value lives in the operating system's credential store on macOS and
-- Windows, and on Linux in the daemon's secrets.json items file, sealed through
-- systemd's credential service where it can seal; a Mac's service running while
-- the person is logged out keeps it plain in that same file. A step parameter
-- stores only secret://<scope>/<name>, resolved when the step runs.
CREATE TABLE workflow_secrets (
  id                TEXT PRIMARY KEY,
  -- Only the selected slot resolves. A replacement and the retired value both use the
  -- removal slot, swapping places with the selected slot in one transaction.
  value_slot        TEXT NOT NULL UNIQUE,
  removal_slot      TEXT UNIQUE CHECK(removal_slot IS NULL OR removal_slot <> value_slot),
  scope             TEXT NOT NULL
                    CHECK(scope IN ({secret_scopes})),
  scope_ref         TEXT NOT NULL,                 -- the project's id; '' for a shared one
  -- Lowercase letters, digits and hyphens, starting with a letter or digit, at
  -- most 64 characters.
  name              TEXT NOT NULL
                    CHECK(length(name) BETWEEN 1 AND 64 AND name GLOB '[a-z0-9]*'
                      AND name NOT GLOB '*[^a-z0-9-]*'),
  created_at        TEXT NOT NULL,
  updated_at        TEXT NOT NULL,                 -- the last value replacement
  -- An unfinished create or delete hides the whole row and owes both slots' removal.
  removal_requested_at TEXT,
  CHECK((scope = '{shared}') = (scope_ref = '')),
  UNIQUE(scope, scope_ref, name)
) STRICT;

-- ---------------------------------------------------------------------------
-- workflow_drafts: the builder's unsaved draft, so it survives a reload.
-- ---------------------------------------------------------------------------
-- One per saved workflow and one for a new workflow, keyed ''. No foreign key,
-- because '' names no definition.
CREATE TABLE workflow_drafts (
  definition_id            TEXT PRIMARY KEY,
  based_on_version_number  INTEGER,                -- NULL for a new workflow
  restored_version_number  INTEGER,                -- package lock source after Restore
  document_json            TEXT NOT NULL
                           CHECK(json_valid(document_json)),
  updated_at               TEXT NOT NULL,
  CHECK(definition_id <> '' OR (based_on_version_number IS NULL AND restored_version_number IS NULL))
) STRICT;
"
    )
}
