# Workflow Tables (Plan-014)

The workflow tables of the daemon's one SQLite schema. The [Local SQLite Schema](local-sqlite-schema.md) holds its pragmas, its conventions and every other area.

The [tool receipts for an unfinished step](#tool-receipts-for-an-unfinished-step) survive a rebuild of the run and step projections.

Full workflow-engine schema. Its tables hold the definitions and their version chain, the runs, the append-only gate history (C-13/I5), a form step's draft, the per-step record, the armed triggers, the webhook tokens, the per-node key-value store, the workflow secrets' records and the builder's unsaved drafts ([Spec-015 §Interfaces And Contracts](../../specs/015-workflow-authoring-and-execution.md#interfaces-and-contracts)). `session_events` remains canonical truth. Table 1 is current state that changes in place: a definition's settings outside the hash, and its current body on a save. Tables 2 and 4 never change once written. Tables 3 and 6 are rebuildable projections. Tables 7 to 10 are MUTABLE truth: what this machine is armed to do next and which secrets it holds are facts no event history can reconstruct, so the durable row is the truth and an in-process timer is only a cache over it, re-armed from the row after a restart ([Spec-015 §Truth vs projection vs ephemeral (SA-24)](../../specs/015-workflow-authoring-and-execution.md#truth-vs-projection-vs-ephemeral-sa-24)). Tables 5 and 11, a form step's draft and the builder's unsaved drafts, are durable state with no timer: what the person has drafted but not saved is in no event, so the row holds it. Every column of tables 3 and 6 rebuilds from the log, a waiting step's `wait_deadline_at` from the `workflow.phase.suspended` that carries it, and the deadline timer is a cache over that column, re-armed from the row after a restart.

The normalized-table-over-blob shape and the rebuildable-projection split align with industry persistence precedents: durable-execution engines persist normalized state per run rather than monolithic blobs ([Restate — What is Durable Execution](https://restate.dev/what-is-durable-execution)); and large-engine persistence tiers separate hot live state from cold archive ([Argo Workflows — Workflow Archive](https://argo-workflows.readthedocs.io/en/latest/workflow-archive/)). [Spec-015 §References](../../specs/015-workflow-authoring-and-execution.md#references) enumerates the full primary-source corpus.

**Canvas geometry is stored, and it is not definition bytes.** A document's own `layout` section — a position per node, an optional viewport and the sticky notes — sits **outside** the hashed body and outside the BLAKE3 preimage, and is persisted in a `layout_json` column beside the body on `workflow_definitions` and on `workflow_versions` ([Workflow Graph Model §Canvas layout is not definition bytes (SA-32)](../../domain/workflow-graph-model.md#canvas-layout-is-not-definition-bytes-sa-32)). It is part of the document rather than a client's private note, so it travels with the document — the file form carries it as an optional section, and a document that arrives with none is laid out deterministically, left to right, by the same layout library in the daemon and in the renderer, so a definition is never unopenable and opens the same way twice. Because no byte the engine reads changes with it, a drag mints no version and enters no rebuild; it is not a storage tier of its own. Park-and-resume is the `waiting` status on tables 3 and 6, with a waiting step's cause, its armed resume instant, the spent account an `account` wait groups under and its deadline on the step's row; its always-on engine event record lands on the Plan-017-owned bounded-retention diagnostic tier ([Spec-015 §Engine event record (SA-40)](../../specs/015-workflow-authoring-and-execution.md#engine-event-record-sa-40)), whose buckets are log files in the daemon's data folder, never tables of this schema (Plan-014 CP-014-9).

```sql
-- ========================================================================
-- 1. workflow_definitions — one row per workflow: its current document and its settings outside the hash
-- ========================================================================
-- Owner: Plan-014
-- Rules: C-1 (one document plus a typed TypeScript SDK), C-8 (schema version marker)
CREATE TABLE workflow_definitions (
  id                   TEXT PRIMARY KEY,               -- UUID v7; NOT the content hash
  name                 TEXT NOT NULL,                  -- author-facing name, in the person's own casing
  name_folded          TEXT NOT NULL,                  -- the full-Unicode case fold of name, written by the store on every insert and rename
  content_hash         TEXT NOT NULL,                  -- BLAKE3 over JCS-canonicalized definition body
  schema_version       TEXT NOT NULL                   -- the document's own schemaVersion, verbatim; V1 value '2' (Spec-015 §Required Behavior). A string rather than a number so a later '2.1' round-trips
                       CHECK(schema_version GLOB '[0-9]*'),
  definition_body      TEXT NOT NULL,                  -- JSON (canonicalized per RFC 8785); full author-supplied definition
  layout_json          TEXT,                           -- JSON: the document's own layout section — a position per node, an optional viewport, the sticky notes. OUTSIDE the content_hash preimage, so editing it mints no version; NULL = written with no layout, which opens laid out deterministically left to right
  -- The workflow's tags: matched ignoring case, nested with '/', no spaces. Set from the builder
  -- header or by an agent through the workflow authoring call; OUTSIDE the content_hash preimage, so
  -- a change mints no version. The Workflows tab's row and its tag filter read them.
  tags                 TEXT NOT NULL DEFAULT '[]'
                       CHECK(json_valid(tags) AND json_type(tags) = 'array'),
  -- The workflow's own permission level, set from the builder's level pill and starting at 'yolo':
  -- every run of the workflow uses it wherever the run lives, and a live run takes a change from its
  -- next step. OUTSIDE the content_hash preimage, so a change mints no version.
  permission_level     TEXT NOT NULL DEFAULT 'yolo'
                       CHECK(permission_level IN ('readonly','ask','reviewed','sandboxed','yolo')),
  -- The workflow's background-browser pick, set from the builder's browser pill and starting at
  -- 'settingsDefault': every later run of the workflow uses it, a live run keeping the browser it
  -- started with. OUTSIDE the content_hash preimage, so a change mints no version.
  background_browser   TEXT NOT NULL DEFAULT 'settingsDefault'
                       CHECK(background_browser IN ('settingsDefault','sandboxed','notSandboxed')),
  -- The provider whose sandbox and shell the workflow's command steps run in, set from the builder
  -- and prefilled at create where a provider has an account marked Default: a run reads it when it
  -- starts. NULL until one is chosen; a person can change it but not clear it. No CHECK, since a
  -- provider is an open id. OUTSIDE the content_hash preimage, so a change mints no version.
  provider             TEXT,
  -- The node's pinned test data: an item array per node id. OUTSIDE the content_hash preimage and on
  -- the definition only, so a pin mints no version; NULL = nothing pinned.
  pin_data_json        TEXT
                       CHECK(pin_data_json IS NULL OR (json_valid(pin_data_json) AND json_type(pin_data_json) = 'object')),
  -- The saved webhook's latest call, including refusals before a token exists. A queued call
  -- retains its original fire time and can change outcome only while it is still the latest.
  -- Both fields are NULL before the first call and after removing or replacing the trigger.
  webhook_last_fire_at       TEXT,
  webhook_last_fire_outcome  TEXT
                             CHECK(webhook_last_fire_outcome IS NULL OR webhook_last_fire_outcome IN ('started','skipped','waiting','tokenMismatch','disabled','invalidBody','refused')),
  -- The workflow's own session, where every run no chat asked for lives: stored here when that
  -- session is made, on the workflow's first such run; NULL until then. The end-of-run results
  -- row skips a run in this session, and a child run.
  own_session_id       TEXT,
  created_at           TEXT NOT NULL,
  created_by           TEXT,                           -- the device the save came from
  updated_at           TEXT NOT NULL,                  -- the last change to the row: a save, a rename, a layout, tags, level or pin write, or the soft delete; the Workflows tab's row reads it
  deleted_at           TEXT,                           -- the soft delete: set when the person deletes the workflow, whose runs keep their pinned versions; NULL while it is in the library
  CHECK((webhook_last_fire_at IS NULL) = (webhook_last_fire_outcome IS NULL))
) STRICT;

-- One library, so a name names one workflow: unique among the workflows not deleted ignoring case,
-- on the stored fold key, the same rule agent definition names follow, and a deleted workflow's name
-- can be used again. A save, an import or a create whose name another workflow holds in any letter
-- case is refused with workflow.definition.refused (finding nameTaken).
CREATE UNIQUE INDEX idx_workflow_definitions_name_folded ON workflow_definitions(name_folded) WHERE deleted_at IS NULL;
CREATE INDEX idx_workflow_definitions_content_hash ON workflow_definitions(content_hash);

-- A saved document never changes in place: a save writes a new immutable row in workflow_versions and
-- moves this row's current body, hash and name to it. The columns outside the hash change here alone.

-- ========================================================================
-- 2. workflow_versions — definition history chain (F13 additive versioning)
-- ========================================================================
-- Owner: Plan-014
-- Rules: F13 / C-8 version-API-at-V1; see Spec-015 §Required Behavior
CREATE TABLE workflow_versions (
  id                   TEXT PRIMARY KEY,               -- UUID v7
  definition_id        TEXT NOT NULL REFERENCES workflow_definitions(id),
  version_number       INTEGER NOT NULL,               -- monotonic per definition_id
  parent_version_id    TEXT REFERENCES workflow_versions(id), -- NULL at version_number=1
  parent_content_hash  TEXT,                           -- BLAKE3 of parent definition body; NULL at version 1
  content_hash         TEXT NOT NULL,                  -- BLAKE3 of THIS version's body
  schema_version       TEXT NOT NULL                   -- THIS version's own schemaVersion, verbatim, stored beside the body, which holds only the hashed members
                       CHECK(schema_version GLOB '[0-9]*'),
  definition_body      TEXT NOT NULL,                  -- JSON (canonicalized per RFC 8785); THIS version's full definition document — name, the trigger node, the nodes and the edges (Workflow Graph Model §Graph model — nodes, ports, and edges (SA-29)) — the BLAKE3 preimage of content_hash, so a version read serves the whole document parsed from this body and read -> export reproduces the canonical bytes verbatim (storing the nodes alone would leave a later version's name and trigger unreconstructable against content_hash; not a duplicate of workflow_definitions.definition_body above — that row carries the definition's current author-supplied body, each version row snapshots its own immutable bytes)
  layout_json          TEXT,                           -- JSON: this version's layout section, snapshotted beside its immutable body and outside content_hash's preimage, so an export of any version reproduces the file form it was written as
  author_note          TEXT,                           -- opt-in changelog message
  created_at           TEXT NOT NULL,
  created_by           TEXT,                           -- the device the save came from
  saved_by_json        TEXT NOT NULL                    -- person or agent id and name at save time, retained with the version
                       CHECK(json_valid(saved_by_json) AND json_type(saved_by_json) = 'object'),
  code_locks_json      TEXT NOT NULL DEFAULT '{}'          -- JSON object: each full-tier Code node's package lock (with the package list the lock was made from), keyed by node id, written when this version is saved and carried forward for a node whose code did not change; a Restore's version carries the locks of the version it repeats whole, and a Duplicate's first version those of the version it copied; '{}' where the version locks none. The step's code itself is a param inside definition_body
                       CHECK(json_valid(code_locks_json) AND json_type(code_locks_json) = 'object'),
  UNIQUE(definition_id, version_number)                -- two versions may hold the same bytes: Restore saves an older version again as the newest, and history is never rewritten
) STRICT;

CREATE INDEX idx_workflow_versions_definition ON workflow_versions(definition_id, version_number DESC);
CREATE INDEX idx_workflow_versions_parent ON workflow_versions(parent_version_id)
  WHERE parent_version_id IS NOT NULL;

-- ========================================================================
-- 3. workflow_runs — one row per run: status, timings, trigger, chain
-- ========================================================================
-- Owner: Plan-014
-- A run's row and its step data on workflow_steps are kept until the person deletes the run or its
-- session; nothing drops them on a timer. A run's time cap is the
-- one `Stop a run after` setting on Settings › Runtime, off by default, and time spent waiting on a person
-- does not count against it; no run carries a cap, a step budget or a pool reservation of its own.
CREATE TABLE workflow_runs (
  id                        TEXT PRIMARY KEY,          -- the workflow run id, an event-sourced UUID; run_execution_contexts keys the captured context of a run that works in a repository by it
  workflow_version_id       TEXT NOT NULL REFERENCES workflow_versions(id), -- the version the run runs: the one it started on until an accepted re-pin (`workflow.run.resumed` naming the version joined) moves it
  session_id                TEXT NOT NULL,             -- the asking chat's session, or the workflow's own session for a run no chat asked for
  provider                  TEXT,                      -- the workflow's provider as the run started, which a restart reads; NULL when the workflow named none
  status                    TEXT NOT NULL DEFAULT 'new'
                            CHECK(status IN (
                              'new','running','waiting','succeeded','failed','stopped','canceled','crashed'
                            )),
  mode                      TEXT NOT NULL
                            CHECK(mode IN ('manual','trigger','webhook','chat','agent','retry','subWorkflow')),
  trigger_json              TEXT NOT NULL DEFAULT '{}' -- JSON: the trigger record — which trigger node started the run and with what
                            CHECK(json_valid(trigger_json)),
  node_run_json             TEXT                       -- JSON: the node a node run (`Run this node`, `Run from here`) targets and its scope, `{nodeId, scope}`; NULL on a whole run. A node run that reuses its trigger's step writes no trigger row
                            CHECK(node_run_json IS NULL OR json_valid(node_run_json)),
  retried_run_id            TEXT                       -- the run a retry (`workflow.run.retry`) retries, from its `workflow.run.started`; its own start keeps the original mode in retriedMode, so deleting that run cannot change result posting. NULL on every run that is not a retry; run ids are event-sourced, so no foreign key
                            CHECK((mode = 'retry') = (retried_run_id IS NOT NULL)),
  started_by                TEXT NOT NULL              -- JSON: who or what started it: the user, a schedule, chat, an agent, a webhook, a file event or a parent workflow
                            CHECK(json_valid(started_by)),
  started_at                TEXT NOT NULL,             -- RFC 3339 UTC: when the run was started by the request, fire or call that asked for it, the instant of its `workflow.run.started`; the run reads `new` from then until the engine admits it
  finished_at               TEXT,
  -- Result
  error_json                TEXT                        -- JSON: the run's typed error, the contracts' WorkflowStepError; NULL unless status in ('failed','canceled','crashed')
                            CHECK(error_json IS NULL OR json_valid(error_json)),
  summary                   TEXT,                      -- the run's one summary line, which a `Write a summary` step writes on the run; NULL until one does
  -- Chains: a run that starts runs. Every row names its chain's first run; the first run's own row
  -- counts the runs the chain has started and records the person's answer to the chain's question,
  -- which is itself a row in workflow_gate_resolutions, so a chain needs no table of its own.
  chain_root_run_id         TEXT NOT NULL,             -- the chain's first run; the run's own id for a first run
  chain_from_error          INTEGER NOT NULL DEFAULT 0 -- 1 when an error trigger joined the chain
                            CHECK(chain_from_error IN (0,1)),
  chain_run_count           INTEGER,                   -- first run only: runs the chain has started, the first included, incremented in the transaction that creates each run
  chain_kept_going          INTEGER                    -- first run only: 1 once the person answered `Keep going`
                            CHECK(chain_kept_going IS NULL OR chain_kept_going IN (0,1)),
  kept                      INTEGER NOT NULL DEFAULT 0 -- the run's Keep mark: deleting old runs (workflow.run.purge) leaves a kept run
                            CHECK(kept IN (0,1)),
  -- Time waited on people: the run's cap does not count it
  person_wait_since         TEXT,                      -- set while the run waits only on people, from its workflow.run.waiting where no step holds an 'account' wait; the statement that moves the run off 'waiting' clears it
  person_wait_ms            INTEGER NOT NULL DEFAULT 0 -- milliseconds the run has waited on people, added to as each such wait ends; two waits at once count once
                            CHECK(person_wait_ms >= 0),
  CHECK((chain_root_run_id = id) = (chain_run_count IS NOT NULL)),
  CHECK((chain_run_count IS NULL) = (chain_kept_going IS NULL)),
  CHECK(person_wait_since IS NULL OR status = 'waiting')
) STRICT;

CREATE INDEX idx_workflow_runs_session ON workflow_runs(session_id, id);  -- deleting old runs pages in session order, each page seeking past the last one's final run
CREATE INDEX idx_workflow_runs_status ON workflow_runs(status)
  WHERE status IN ('new','running','waiting');
CREATE INDEX idx_workflow_runs_chain ON workflow_runs(chain_root_run_id);  -- `Stop them all` cancels every run of the chain still going
CREATE INDEX idx_workflow_runs_version ON workflow_runs(workflow_version_id);
CREATE INDEX idx_workflow_runs_started ON workflow_runs(started_at, id);  -- the runs list pages newest first by start, ties broken by id
CREATE INDEX idx_workflow_runs_unfinished ON workflow_runs(started_at)
  WHERE finished_at IS NULL;  -- the engine's deadline clock reads every unfinished run's cap, a failed park among them
CREATE INDEX idx_workflow_runs_session_unfinished ON workflow_runs(session_id, started_at, id)
  WHERE finished_at IS NULL;  -- the restart reads a session's unfinished runs alone, oldest first

-- A standalone delete records the host and any distribution's original data,
-- parent and run directory identities including their generations. Names derive
-- from the ids. Cleanup can outlive the session. Replay never changes this row.
-- Each disk keeps its original identities until removal is confirmed. A live
-- run takes precedence over a stale record. Backup and restore select only
-- live run captures. Restore retains only local removal proofs for runs absent
-- from both the live and the incoming database.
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

-- Each artifact id a run reserves before it stores a payload under it, ahead of the write that
-- names the payload: a start's, before its run's row, and a turn's, before the turn's write (a turn
-- reserves a block of ids in one write at its first payload over the inline cap). A start's run
-- write deletes the run's rows and a turn's write those of its ids, but an artifact's that may be
-- stored and that no row names; a start or turn whose write never lands deletes each payload with
-- its row, keeping the row of one that will not delete. A row left is what a stop cut or a cleanup
-- could not finish, which the restart deletes once its run is not under way. Run ids are
-- event-sourced, so no foreign key.
CREATE TABLE workflow_payload_reservations (
  artifact_id               TEXT PRIMARY KEY,
  session_id                TEXT NOT NULL,
  workflow_run_id           TEXT NOT NULL
) STRICT;
CREATE INDEX idx_workflow_payload_reservations_session ON workflow_payload_reservations(session_id);
CREATE INDEX idx_workflow_payload_reservations_run ON workflow_payload_reservations(workflow_run_id);

-- ========================================================================
-- 4. workflow_gate_resolutions — append-only per C-13 / I5
-- ========================================================================
-- Owner: Plan-014
-- Rule: C-13 append-only approval history; the invariant
-- is I5 in Spec-015 §Pitfalls To Avoid.
CREATE TABLE workflow_gate_resolutions (
  id                         TEXT PRIMARY KEY,          -- UUID v7
  workflow_run_id            TEXT NOT NULL REFERENCES workflow_runs(id),
  sequence                   INTEGER NOT NULL,          -- per-run monotonic starting at 1
  node_id                    TEXT,                      -- the human.approval node answered; NULL for a chain's question, which belongs to the run
  -- Gate identity
  gate_kind                  TEXT NOT NULL
                             CHECK(gate_kind IN (
                               'human.approval','chain'
                             )),
  approval_category          TEXT                       -- mirrors Plan-009 approval_requests.category when applicable
                             CHECK(approval_category IS NULL OR approval_category IN (
                               'toolExecution','fileWrite','networkAccess','destructiveGit','gate'
                             )),
  approval_request_id        TEXT NOT NULL,             -- the Plan-009 approval request this gate answered
  -- Resolution
  outcome                    TEXT NOT NULL
                             CHECK(outcome IN ('approved','rejected')),
  device_id                  TEXT NOT NULL,             -- the answering device, as on approval_resolutions
  resolved_at                TEXT NOT NULL,
  decision_context           TEXT NOT NULL DEFAULT '{}', -- JSON: scope, resource, reason text, etc.
  UNIQUE(workflow_run_id, sequence),
  CHECK((gate_kind = 'human.approval') = (node_id IS NOT NULL))
) STRICT;

CREATE INDEX idx_gate_resolutions_node ON workflow_gate_resolutions(workflow_run_id, node_id)
  WHERE node_id IS NOT NULL;
CREATE INDEX idx_gate_resolutions_approval ON workflow_gate_resolutions(approval_request_id);

-- Rows are never updated; they are removed only with their run. Each row's id is the gateResolutionId that the session's workflow.gate.resolved event carries.

-- ========================================================================
-- 5. human_phase_form_state — daemon-held draft of a form step
-- ========================================================================
-- Owner: Plan-014
-- Carries a form step's drafts (Spec-015 §Human form drafts (SA-26)), keyed by run and node.
-- Written through `workflow.humanForm.draft.update`; each autosave bumps the row's own
-- draft version. A client never keeps a form draft in window storage.
CREATE TABLE human_phase_form_state (
  id                      TEXT PRIMARY KEY,           -- UUID v7
  workflow_run_id         TEXT NOT NULL REFERENCES workflow_runs(id),
  node_id                 TEXT NOT NULL,              -- the form node in the run's pinned definition
  draft_json              TEXT NOT NULL DEFAULT '{}', -- JSON: current form field values
  draft_version           INTEGER NOT NULL DEFAULT 1, -- bumps on each autosave tick; optimistic-concurrency token
  submitted               INTEGER NOT NULL DEFAULT 0  -- boolean; 1 terminal
                          CHECK(submitted IN (0,1)),
  created_at              TEXT NOT NULL,
  updated_at              TEXT NOT NULL,
  UNIQUE(workflow_run_id, node_id)                    -- one draft row per (run, form node)
) STRICT;

CREATE INDEX idx_human_phase_form_state_step ON human_phase_form_state(workflow_run_id, node_id)
  WHERE submitted = 0;

-- ========================================================================
-- 6. workflow_steps — one row per step attempt (projection over the events
--     the run, approval and form pipelines already emit)
-- ========================================================================
-- Owner: Plan-014
-- A projection, not a second account of the run: every field below is derivable from the log, which is
-- what keeps one step's history a function of the events rather than a parallel record. wait_deadline_at
-- comes from the workflow.phase.suspended that suspends the step, and the deadline timer is a cache over
-- it, re-armed from the row when the daemon starts.
CREATE TABLE workflow_steps (
  workflow_run_id   TEXT NOT NULL REFERENCES workflow_runs(id),
  node_id           TEXT NOT NULL,                 -- the node in the pinned definition this attempt ran
  attempt           INTEGER NOT NULL,              -- 1-based; a retry of the same node at the same point
  execution_index   INTEGER NOT NULL,              -- per-run total order: the faithful what-happened-when order for a branching run, independent of graph shape
  source_json       TEXT NOT NULL DEFAULT '[]'     -- JSON array, one entry per input slot: the edge that ACTUALLY fed it and which run of the source produced it (null for a slot nothing fed), so a run page can say this merge consumed the third run of a loop
                    CHECK(json_valid(source_json) AND json_type(source_json) = 'array'),
  status            TEXT NOT NULL
                    CHECK(status IN ('pending', 'running', 'waiting', 'waitingMemory', 'succeeded', 'failed', 'stopped', 'skipped', 'canceled')),
                                                 -- 'waitingMemory' = held by the memory gate before it starts; 'canceled' = running or waiting when its run ended failed or canceled, or on a branch a first-to-arrive merge took no input from
  wait_cause        TEXT                         -- what a waiting step waits on: a person ('approval', 'form', 'reply'), its chain's question ('chain'), or a spent provider account ('account')
                    CHECK(wait_cause IS NULL OR wait_cause IN ('approval', 'form', 'reply', 'chain', 'account')),
  resume_at         TEXT,                        -- the instant a step parked on a spent account resumes itself, where one is armed; NULL where none is, which reads as awaiting resume
  wait_account_id   TEXT,                        -- a step waiting on 'account': the spent provider account, which workflow.run.attention.list groups by, so every run waiting on one account presents as one entry
  wait_deadline_at  TEXT,                        -- the instant a step waiting on a person gives up, set only where its Timeout is
  wait_started_at   TEXT,                        -- when the step started waiting, set exactly while status = 'waiting'; the attention list's waiting-since and its oldest-first order read it
  wait_id           TEXT,                        -- the waitId a person's answer names, from the step's workflow.phase.suspended, set exactly while a wait on 'approval', 'form' or 'reply' holds the step and unique where set, so an answer finds its run and step after a restart
  started_at        TEXT NOT NULL,
  finished_at       TEXT,                          -- NULL until the step settles
  -- The payload refs a step panel reads, each stored as the JSON WorkflowPayloadRef shape so a
  -- run read stays bounded whatever the step produced: under the 64 KiB inline bound the payload is
  -- items on this row, above it an artifact through the ordinary ingest pipeline and this row keeps the
  -- reference.
  input_ref         TEXT NOT NULL
                    CHECK(json_valid(input_ref)),
  output_ref        TEXT NOT NULL
                    CHECK(json_valid(output_ref)),
  log_ref           TEXT NOT NULL
                    CHECK(json_valid(log_ref)),
  run_variables_ref TEXT                           -- assignments a completed step made or a reused skip replayed
                    CHECK(run_variables_ref IS NULL OR json_valid(run_variables_ref)),
  pin_hash          TEXT                           -- a step that gave its node's pinned items in a manual run: the content hash of that pin, from its workflow.step.started, so a later partial run tells a pin added, changed or removed; on a reused skip, the hash its source step recorded, from its workflow.step.skipped; NULL on every other step
                    CHECK(pin_hash IS NULL OR status <> 'pending'),
  reused_from_json  TEXT                           -- JSON: on a skip a partial run reused, the step whose data it carries and the version that step's run executed (`$.workflowVersionId`), as its workflow.step.skipped names them; NULL on every other step
                    CHECK(reused_from_json IS NULL
                      OR (status = 'skipped' AND json_valid(reused_from_json))),
  -- JSON array: how many items each main output holds, in output order, the error output last, so
  -- output_ref's one joined list splits back into one list per output handle; '[]' until the step
  -- settles with outputs.
  output_item_counts_json TEXT NOT NULL DEFAULT '[]'
                    CHECK(json_valid(output_item_counts_json)
                      AND json_type(output_item_counts_json) = 'array'),
  -- Read costs by queued step key and descendant run from usage events and their recorded prices.
  error_json        TEXT                           -- JSON: the typed step error (message plus the node it belongs to); NULL on every non-failed status
                    CHECK(error_json IS NULL OR json_valid(error_json)),
  advisories_json   TEXT                           -- JSON array of non-fatal hints — an unwired branch that dropped items, a deprecated param, a truncated output. Never errors, and NULL where the step attached none
                    CHECK(advisories_json IS NULL OR (json_valid(advisories_json) AND json_type(advisories_json) = 'array')),
  permission_level  TEXT                           -- an agent step whose account cannot run its run's level: the level it ran at in its place, from its workflow.step.started; NULL on every other step
                    CHECK(permission_level IS NULL OR permission_level IN ('readonly','ask','reviewed','sandboxed','yolo')),
  decline_reason    TEXT,                          -- the words typed with the Decline on a command step's own approval card that failed it, from its workflow.step.failed; NULL on every other step and on a bare decline
  cancellation_reason TEXT                         -- a canceled step: why, from its workflow.step.canceled ('siblingFailure', 'siblingStopped', 'runCanceled' or 'mergeFirstToArrive'); NULL on every other step and on a cancel with no recorded cause
                    CHECK(cancellation_reason IS NULL OR (status = 'canceled'
                      AND cancellation_reason IN ('siblingFailure', 'siblingStopped', 'runCanceled', 'mergeFirstToArrive'))),
  total_memory_wait_ms INTEGER NOT NULL DEFAULT 0  -- milliseconds the memory gate held the step, summed over its holds, each from its first workflow.phase.waitingOnMemory to the event that ends it
                    CHECK(total_memory_wait_ms >= 0),
  PRIMARY KEY (workflow_run_id, node_id, attempt, execution_index),  -- the whole WorkflowStepKey the contracts address a step by; with node_id after the run id it also serves a lookup by run and node
  UNIQUE(workflow_run_id, execution_index),      -- the execution index is a total order per run
  CHECK((status = 'waiting') = (wait_cause IS NOT NULL)),
  -- The live wait state clears in the same statement that moves the step out of 'waiting'.
  CHECK((status = 'waiting') = (wait_started_at IS NOT NULL)),
  CHECK(status = 'waiting' OR (resume_at IS NULL AND wait_account_id IS NULL AND wait_deadline_at IS NULL)),
  CHECK(wait_cause = 'account' OR (resume_at IS NULL AND wait_account_id IS NULL)),
  CHECK(wait_deadline_at IS NULL OR wait_cause IN ('approval', 'form', 'reply')),
  CHECK((wait_id IS NOT NULL) = (status = 'waiting' AND wait_cause IN ('approval', 'form', 'reply'))),
  CHECK(decline_reason IS NULL OR status = 'failed')
) STRICT;

CREATE INDEX idx_workflow_steps_resume ON workflow_steps(resume_at)
  WHERE resume_at IS NOT NULL;                   -- the resume sweep's scan
CREATE INDEX idx_workflow_steps_wait_deadline ON workflow_steps(wait_deadline_at)
  WHERE wait_deadline_at IS NOT NULL;            -- re-arming the deadline timers at start
CREATE INDEX idx_workflow_steps_wait_account ON workflow_steps(wait_account_id)
  WHERE wait_account_id IS NOT NULL;             -- one attention entry per spent account
CREATE UNIQUE INDEX idx_workflow_steps_wait_id ON workflow_steps(wait_id)
  WHERE wait_id IS NOT NULL;                     -- an answer finds its waiting step by its waitId
CREATE INDEX idx_workflow_steps_node_finished ON workflow_steps(node_id, finished_at);  -- a partial run's plan reads each node's newest settled step

-- ========================================================================
-- 7. workflow_triggers — one row per armed trigger (MUTABLE TRUTH)
-- ========================================================================
-- Owner: Plan-014
-- Arming is durable and the in-process timer is only a cache over these rows: on daemon start, after
-- the projection rebuild, every enabled workflow re-arms from them. No event history can reconstruct
-- what this machine is armed to do next, which is why the row is the truth.
CREATE TABLE workflow_triggers (
  definition_id     TEXT NOT NULL REFERENCES workflow_definitions(id),
  node_id           TEXT NOT NULL,                 -- the trigger node in the definition
  kind              TEXT NOT NULL,                 -- the trigger node kind, in the node catalog's own vocabulary; no CHECK list, because the catalog owns it and a copy here would go stale behind it
  config_hash       TEXT NOT NULL,                 -- over the trigger's own params: a re-arm compares it, so an unchanged trigger is not disarmed and re-armed for a save that did not touch it
  next_fire_at      TEXT,                          -- NULL where the kind has no schedule (a webhook, a chat start) or while disarmed
  last_fire_at      TEXT,                          -- NULL until it has fired once
  -- Saved with the recovered timer, independent of any overlap skip.
  last_missed_fire_json TEXT CHECK(last_missed_fire_json IS NULL OR json_valid(last_missed_fire_json)),
  -- Only the next delivery can carry that decision. Disarming drops the delivery.
  missed_fire_pending INTEGER NOT NULL DEFAULT 0 CHECK(missed_fire_pending IN (0, 1)),
  last_skipped_at   TEXT,
  running_since     TEXT,
  enabled           INTEGER NOT NULL DEFAULT 0
                    CHECK(enabled IN (0, 1)),      -- a workflow is enabled or not as a whole: enabling arms every trigger it declares, disabling disarms all of them
  PRIMARY KEY (definition_id, node_id),
  CHECK((last_skipped_at IS NULL) = (running_since IS NULL))
) STRICT;

CREATE INDEX idx_workflow_triggers_due ON workflow_triggers(next_fire_at)
  WHERE enabled = 1 AND next_fire_at IS NOT NULL;  -- the arming sweep's only scan

-- ========================================================================
-- 8. workflow_webhook_tokens — one row per saved webhook that has a token
--     (MUTABLE TRUTH)
-- ========================================================================
-- Owner: Plan-014
-- The bearer token the loopback listener checks. Only its hash is stored: a stolen database must not
-- yield a working token, and the listener compares a hash to a hash.
CREATE TABLE workflow_webhook_tokens (
  definition_id     TEXT PRIMARY KEY REFERENCES workflow_definitions(id),
  generation_id     TEXT NOT NULL,                 -- new UUID on creation and each rotation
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

-- ========================================================================
-- 9. workflow_node_state — the per-(workflow, node) key-value store
--     (MUTABLE TRUTH)
-- ========================================================================
-- Owner: Plan-014
-- Trigger cursor state — the last session event read, the last file-watch stamp — lives here and NEVER
-- on the document, so the document stays hashable and safe to edit: a cursor written into the body
-- would change the content hash on every fire and mint a version for nothing. It also holds the values a
-- `Keep for later runs` step keeps: one entry per (workflow, name), with the value, the run that kept it and
-- when. A value over 64 KiB is kept as a file and read back the same way, by the rule a step's payload over
-- the inline bound follows; artifact_id names that file, so a value is never told apart by its shape. Kept
-- values belong to the workflow, not to a version: saving, restoring or duplicating a version leaves them, a
-- duplicate starts with none, and `workflow.keptValue.clear` or deleting the workflow removes them.
-- A run removes artifacts of values it replaced or could no longer keep after deletion and records
-- failures beside its committed turn. Clear and delete put artifact and run IDs in
-- workflow_definition_removals before dropping their names. Cleanup resumes after restart and
-- leaves artifacts that another value still names.
-- The overlap slot (waiting) and paused starts (start:*) store the version and original occurrence.
-- A webhook release checks the saved version and current start policy, independent of token rotation.
CREATE TABLE workflow_node_state (
  definition_id     TEXT NOT NULL REFERENCES workflow_definitions(id),
  node_id           TEXT NOT NULL,               -- '' for a kept value, which belongs to the workflow rather than to one node
  key               TEXT NOT NULL,               -- a cursor's key, or a kept value's name
  value_json        TEXT NOT NULL
                    CHECK(json_valid(value_json)),
  artifact_id       TEXT,                        -- the payload artifact a kept value above the inline cap is kept in, whose reference value_json then holds; NULL for a value kept inline and for trigger cursor state
  kept_revision_id  TEXT,                        -- fresh for each write of a kept value
  kept_by_run_id    TEXT,                        -- the run that kept the value; NULL for trigger cursor state
  updated_at        TEXT NOT NULL,               -- when the value was written or kept
  PRIMARY KEY (definition_id, node_id, key),
  CHECK((kept_revision_id IS NULL) = (kept_by_run_id IS NULL)),
  CHECK(kept_by_run_id IS NULL OR node_id = ''),
  CHECK(artifact_id IS NULL OR kept_by_run_id IS NOT NULL)
) STRICT;
CREATE INDEX idx_workflow_node_state_artifact ON workflow_node_state(artifact_id)
  WHERE artifact_id IS NOT NULL;

-- ========================================================================
-- 10. workflow_secrets — one row per workflow secret (MUTABLE TRUTH)
-- ========================================================================
-- Owner: Plan-014
-- A secret's record, never its value: the daemon keeps the value as its own item in the operating system's credential store,
-- or in the daemon's secrets.json items file on Linux and on a Mac whose secrets are in it (ADR-036), and no read, reply, event, log or error carries it. A step parameter stores only
-- secret://<scope>/<name>, resolved when the step runs and only in a field its kind marks sensitive.
-- Managed through workflow.secret.create, workflow.secret.update, workflow.secret.delete and
-- workflow.secret.list, from the step's Credential field; nothing on Settings holds them.
CREATE TABLE workflow_secrets (
  id                TEXT PRIMARY KEY,            -- the secretId
  value_slot        TEXT NOT NULL UNIQUE,        -- the selected keychain item
  removal_slot      TEXT UNIQUE CHECK(removal_slot IS NULL OR removal_slot <> value_slot),
  scope             TEXT NOT NULL
                    CHECK(scope IN ('project', 'shared')),  -- never a session
  scope_ref         TEXT NOT NULL,               -- the project record's id at 'project'; '' at 'shared'
  name              TEXT NOT NULL                -- lowercase letters, digits and hyphens, starting with a letter or digit, at most 64 characters
                    CHECK(length(name) BETWEEN 1 AND 64 AND name GLOB '[a-z0-9]*' AND name NOT GLOB '*[^a-z0-9-]*'),
  created_at        TEXT NOT NULL,
  updated_at        TEXT NOT NULL,               -- the last `Replace value`
  -- An unfinished create or delete hides the row and owes both slots' removal.
  -- A replacement stages the new slot in removal_slot, then swaps the slots atomically.
  removal_requested_at TEXT,
  CHECK((scope = 'shared') = (scope_ref = '')),
  UNIQUE(scope, scope_ref, name)                 -- a name taken in its scope is refused with workflow.secret.nameTaken
) STRICT;

-- ========================================================================
-- 11. workflow_drafts — the builder's unsaved draft (durable state, no timer)
-- ========================================================================
-- Owner: Plan-014
-- Written through workflow.draft.update and read back by workflow.draft.read, so a draft survives a
-- reload. One row per saved workflow and one for a new workflow, keyed '' (the convention
-- workflow_node_state.node_id uses); no foreign key, because '' names no definition.
CREATE TABLE workflow_drafts (
  definition_id            TEXT PRIMARY KEY,
  based_on_version_number  INTEGER,                -- NULL for a new workflow
  restored_version_number  INTEGER,                -- package lock source after Restore
  document_json            TEXT NOT NULL
                           CHECK(json_valid(document_json)),
  updated_at               TEXT NOT NULL,
  CHECK(definition_id <> '' OR (based_on_version_number IS NULL AND restored_version_number IS NULL))
) STRICT;
```

**Index rationale + write-amplification estimate:** Per-index query justifications above are sized against SQLite's standard query-planner cost model — partial indexes with `WHERE` clauses are evaluated only over the matching subset, yielding the smallest workable index for the live-set queries ([SQLite — Partial Indexes](https://www.sqlite.org/partialindex.html)). The engine commits the step rows one turn of its loop started or settled in one transaction and hands that turn's events to the event log as one batch — at most 50 events a batch, committed as soon as the writer is free ([Spec-013 §Bounded Queue and Batched Transactions](../../specs/013-persistence-and-recovery.md#bounded-queue-and-batched-transactions)), flushed in one `rusqlite` transaction, which commits each batch atomically and rolls back when it is dropped without a commit ([rusqlite `Transaction`](https://docs.rs/rusqlite/latest/rusqlite/struct.Transaction.html)). Measured, twenty steps starting and finishing together cost 1.3 to 2.3 ms of the daemon's time in one transaction against up to 12.3 ms one by one, and a sustained 10,000 step boundaries cost 17 to 19 µs each, so nothing the engine emits outruns the store under `synchronous = FULL` WAL and no write rate limit is needed ([SQLite — Write-Ahead Logging](https://www.sqlite.org/wal.html)).

## Tool receipts for an unfinished step

[`workflow_schema_sql`](../../../crates/sidekicks-workflow/src/schema.rs) defines `workflow_tool_results` and its cleanup trigger. Each row belongs to one `workflow_run_id`, `execution_index` and `slot`. The row preserves work the event log cannot reconstruct while the step is open.

- A main MCP step stores each item's scrubbed answer under its numeric position in the step. The answer commits with the command receipt so a restart can recover earlier items in order.
- For a connected tool, [`AttachedReceipt`](../../../crates/sidekicks-workflow/src/engine/ports/tool_call.rs) reserves `call/<key>` before dispatch. The key identifies the provider's original call in the calling agent's run and session. The `request_digest` binds the tool, target and arguments. Reusing a key with different input fails. Calls without a stable provider ID remain one-shot.

A null `result_json` means the outcome is pending. A repeated request can rejoin the original MCP command or queued agent, including its original payer. An interrupted Code action with no recorded answer has an unknown outcome and cannot run again under that key. Completed calls return the stored, scrubbed result or failure.

After restart, [`receipt_to_sweep`](../../../crates/sidekicks-mcp/src/client/dispatch/restart_sweep.rs) leaves an unfinished main item to its workflow. A connected command can return to its original caller while both the step and the caller are live. The sweep handles recorded cancellation and session stops. A command that loses its owner settles as unknown. Damaged sessions leave receipts untouched.

Setting `workflow_steps.finished_at` on success, failure, cancellation or stop clears all slots for that execution in the same transaction. Deleting the workflow run cascades to its remaining receipts.
