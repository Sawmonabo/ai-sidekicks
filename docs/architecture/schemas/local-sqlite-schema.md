# Local SQLite Schema

Canonical schema for the local daemon's SQLite database. Each machine keeps its own instance.

The database is one schema, created whole when the daemon first opens it. A feature that changes a table or column updates its definition and callers together. Recreate disposable development data explicitly after an incompatible change. Every table is `STRICT`, so each column is typed `INTEGER`, `REAL`, `TEXT`, `BLOB` or `ANY`, JSON is stored as `TEXT`, and a value that cannot be stored losslessly in its column's type is refused on write rather than kept under a looser affinity. A primary-key column of a `STRICT` table is `NOT NULL` whether or not it says so ([SQLite, STRICT Tables](https://www.sqlite.org/stricttables.html)).

**Storage boundary:** Machine-scoped execution truth and recovery data. See [Data Architecture](../data-architecture.md).

Eleven areas keep their tables in files of their own, beside this one:

- [Session Tables (Plan-001)](local-sqlite-session-tables.md)
- [Session Search Index Tables (ADR-041)](local-sqlite-session-search-tables.md)
- [Workspace and Git Tables (Plan-006, Plan-007, Plan-008)](local-sqlite-workspace-and-git-tables.md)
- [Checkpoint and Recovery Tables (Plan-012)](local-sqlite-checkpoint-and-recovery-tables.md)
- [Orchestration Tables (Plan-013)](local-sqlite-orchestration-tables.md)
- [Workflow Tables (Plan-014)](local-sqlite-workflow-tables.md)
- [Attention Tables (Plan-016)](local-sqlite-attention-tables.md)
- [MCP Governance Tables (Plan-022)](local-sqlite-mcp-governance-tables.md)
- [Provider Account Tables (Plan-023)](local-sqlite-provider-account-tables.md)
- [Agent Definition Tables (Plan-024)](local-sqlite-agent-definition-tables.md)
- [Remote Control Tables (Plan-025)](local-sqlite-remote-control-tables.md)

## Pragmas

```sql
PRAGMA busy_timeout = 5000;     -- first, so a second daemon opening the same fresh file waits out the first one's switch to WAL rather than failing busy
PRAGMA journal_mode = WAL;      -- concurrent readers during writes
PRAGMA synchronous = FULL;      -- set explicitly, for durability (see Spec-013 §Pragmas)
PRAGMA checkpoint_fullfsync = ON; -- on macOS a checkpoint syncs with the drive's full flush (F_FULLFSYNC), so a power cut cannot damage the file; no effect elsewhere
PRAGMA foreign_keys = ON;
PRAGMA secure_delete = ON;      -- deleted content is overwritten with zeros, so a deleted session leaves no readable freed page
PRAGMA cache_size = -2000;      -- on every connection, read-only ones included: SQLite's own 2,000 KiB page cache
PRAGMA cell_size_check = ON;    -- on every connection: each b-tree page is checked as it is first read from disk, so a damaged page fails the read that meets it rather than spreading
PRAGMA trusted_schema = OFF;    -- on every connection: the schema calls only SQLite's own built-in functions
PRAGMA optimize = 0x10012;      -- on the writer, once at open after the schema step and daily as a scheduler job: weighs every table, since reads plan on the read pool's connections, each analyzed under SQLite's 2,000-row limit
```

Five settings keep SQLite's default on purpose. `temp_store` stays a file, since in memory the copy a `VACUUM` builds would hold the whole database in memory. `mmap_size` stays 0, since an I/O error on a mapped page is a signal that ends the process. `auto_vacuum` stays off, since it can make fragmentation worse and the daemon reclaims space with `VACUUM`. `analysis_limit` is not set, since `PRAGMA optimize` sets its own limit and a lower connection limit would replace it. `journal_size_limit` is not set, since the `TRUNCATE` checkpoint after each backup and purge already bounds the write-ahead log.

The writer creates the schema in an empty database. It takes the write lock with `BEGIN IMMEDIATE` and checks again, so two daemons opening one new file create the tables only once. The `session_events` table identifies an initialized store. The writer refuses a nonempty database that lacks this table. On later opens the writer uses the existing tables. A change to SQL formatting has no effect on saved sessions.

---

## Session Events (Plan-001, extended by Plans 004, 012)

```sql
-- Owner: Plan-001 | Extended by: Plan-004 (event taxonomy), Plan-025 (received-row provenance marker), Plan-012 (projection cursors)
CREATE TABLE session_events (
  rowid                  INTEGER PRIMARY KEY,        -- declared, so a VACUUM keeps the search index's keys
  id                     TEXT NOT NULL UNIQUE,       -- ULID or UUID
  session_id             TEXT NOT NULL,              -- real session ULID/UUID, or a reserved daemon-scope sentinel for daemon-scope events (no FK; see Spec-005 §Daemon-Scope Event Binding)
  sequence               INTEGER NOT NULL,           -- monotonic per session
  occurred_at            TEXT NOT NULL,              -- RFC 3339 UTC with ms precision (wall-clock; display + audit)
  monotonic_ns           INTEGER NOT NULL,           -- nanoseconds since the daemon's start on std::time::Instant at emit; within-daemon ordering only (see Spec-013 §Clock Handling)
  category               TEXT NOT NULL,              -- e.g. 'runLifecycle', 'agentOutput', 'toolActivity'
  type                   TEXT NOT NULL,              -- specific event type within category
  actor                  TEXT,                       -- the payload's own actor: the device a connection sent the event from, the agent_id, or 'daemon' on an intervention the daemon made itself; NULL when the payload names none
  payload                TEXT NOT NULL DEFAULT '{}', -- JSON event payload
  content_payload        BLOB,                       -- Agent- and tool-generated prose (Spec-005 §Agent Output + §Tool Activity): the agent message body, the reasoning-update body, tool-call arguments / result / error bodies, and a stopped command's provider summary. Stored as written, never encrypted by the app. A body of 1 KiB or more is compressed with zstd at level 3, and the encoding is recorded in the payload as `contentEncoding: "zstd"`; a smaller body is stored as its UTF-8 bytes. NULL on every row whose event type carries no prose, eventMaintenance rows among them. This column is machine-authored session work product (Spec-020 §PII Data Map).
  correlation_id         TEXT,                       -- links related events
  causation_id           TEXT,                       -- parent event that caused this one
  version                TEXT NOT NULL DEFAULT '1.0'
                         CHECK (version GLOB '[0-9]*.[0-9]*'), -- semver "MAJOR.MINOR" per ADR-017 §Decision #1
                                                               -- (never INTEGER; comparison must parse MAJOR/MINOR as ints —
                                                               -- lexical TEXT comparison is unsafe, e.g. "1.10" < "1.9")
  run_id                 TEXT,                       -- the run the event belongs to, set by the append from the typed event for every event type that carries one; NULL otherwise
  run_version            INTEGER,                    -- the run's progression counter the event was written at, set by the append beside run_id for every event type that carries one; NULL otherwise
  turn_number            INTEGER,                    -- the turn's number within its run, from 1, set by the append beside run_id for the turn start and the three turn ends; NULL otherwise
  join_key               TEXT,                       -- the provider message and block a run's reply or reasoning piece belongs to; on a tool completion that names patched files and on each stored part of them, the completion's id; NULL otherwise
  joins_sequence         INTEGER,                    -- on a piece or stored part that continues an earlier row, the sequence of the row's first piece; NULL on the first piece and on every other event
  target_run_id          TEXT,                       -- the run an event is filed under without being that run's own event, an intervention's target among them; NULL on an event of a run and on a session-level one
  tool_call_id           TEXT,                       -- the tool call a run's tool completion completes; NULL on its stored parts and on every other event
  patch_file_index       INTEGER,                    -- on a stored part of a tool completion's patched files, which is no event of its own, the file's place in the completion's list; NULL on every event
  patch_text_offset      INTEGER,                    -- on a stored part of a file's text, the UTF-8 offset in the text of its first byte; NULL on every other row
  workflow_run_id        TEXT,                       -- the workflow run an event is its own event of, set by the append from the typed event; NULL on every other event (run_id is an agent's run)
  UNIQUE(session_id, sequence)
) STRICT;

-- A session's events of one type in log order, so a read of given types after a position seeks past it and stops at its limit.
CREATE INDEX idx_session_events_type ON session_events(session_id, type, sequence);
CREATE INDEX idx_session_events_skipped ON session_events(session_id) WHERE type = 'session.damagedEvents.skipped';
-- Each tool call a provider moved to the background, few or none, so the start's read across sessions finds those still open without reading their sessions' other rows.
CREATE INDEX idx_session_events_backgrounded ON session_events(session_id, sequence) WHERE type = 'agent.toolCall.backgrounded';
-- One run's events of one type in log order, for the reads that seed a run's turns and that find a live run's agent and newest touch.
CREATE INDEX idx_session_events_run ON session_events(session_id, type, run_id, sequence) WHERE run_id IS NOT NULL;
-- One run's events in log order, read beside the events filed under it.
CREATE INDEX idx_session_events_run_sequence ON session_events(session_id, run_id, sequence) WHERE run_id IS NOT NULL;
-- The events filed under a run that are not its own, in log order.
CREATE INDEX idx_session_events_target_run ON session_events(session_id, target_run_id, sequence) WHERE target_run_id IS NOT NULL;
-- One workflow run's own events in log order, so the restart's read of a few runs never walks the session's other runs.
CREATE INDEX idx_session_events_workflow_run ON session_events(session_id, workflow_run_id, sequence) WHERE workflow_run_id IS NOT NULL;
-- A tool call's completions, newest last, for the read of the patches it left out.
CREATE INDEX idx_session_events_tool_call ON session_events(session_id, tool_call_id, sequence) WHERE tool_call_id IS NOT NULL;
-- A run's newest piece of one type under one message and block, which a later piece joins.
CREATE INDEX idx_session_events_join_key ON session_events(session_id, run_id, type, join_key, sequence, joins_sequence) WHERE join_key IS NOT NULL;
-- Every piece continuing a row, by the row's first piece, in log order.
CREATE INDEX idx_session_events_joins ON session_events(session_id, joins_sequence, sequence) WHERE joins_sequence IS NOT NULL;
-- A completion's stored parts by file and text offset, so a patch read finds the parts of one range of one file without reading the rest.
CREATE INDEX idx_session_events_patch_parts ON session_events(session_id, joins_sequence, patch_file_index, patch_text_offset, sequence) WHERE patch_file_index IS NOT NULL;
-- One run's events that name an actor, in log order, for the read that finds who acts for a run.
CREATE INDEX idx_session_events_run_actor ON session_events(session_id, run_id, sequence) WHERE run_id IS NOT NULL AND actor IS NOT NULL;
CREATE INDEX idx_session_events_correlation ON session_events(correlation_id) WHERE correlation_id IS NOT NULL;
CREATE UNIQUE INDEX idx_session_events_run_terminal_once ON session_events(run_id, run_version) WHERE category = 'runLifecycle' AND type IN ('agent.run.completed', 'agent.run.interrupted', 'agent.run.stopped', 'agent.run.failed');
-- Every started turn gets exactly one end (Spec-005 §Run Lifecycle).
CREATE UNIQUE INDEX idx_session_events_turn_end_once ON session_events(run_id, turn_number) WHERE category = 'runLifecycle' AND type IN ('agent.turn.completed', 'agent.turn.interrupted', 'agent.turn.failed');
-- A turn number starts once in its run.
CREATE UNIQUE INDEX idx_session_events_turn_start_once ON session_events(run_id, turn_number) WHERE category = 'runLifecycle' AND type = 'agent.turn.started';

-- Projection-level terminal-key CHECK (Spec-005 at-most-once terminal emission; assigned to the Plan-004
-- schema work). A CHECK sees only the row being written, never the row an UPDATE replaces, so the guard is a
-- trigger trio: abort any terminal runLifecycle write whose run_id or run_version is NULL. The BEFORE UPDATE leg keys off OLD (the row WAS terminal) and aborts a value-changing key rewrite (NEW key IS NOT OLD, null-safe) or a category/type de-scope — either frees the index entry for a duplicate terminal. The promote leg rejects re-typing any non-terminal row INTO the guarded set (terminal rows are INSERT-only): an OLD-keyed guard alone would let a null-keyed promotion slip both legs and the NULL-distinct UNIQUE index.
CREATE TRIGGER trg_run_terminal_key_insert BEFORE INSERT ON session_events
WHEN NEW.category = 'runLifecycle'
  AND NEW.type IN ('agent.run.completed', 'agent.run.interrupted', 'agent.run.stopped', 'agent.run.failed')
  AND (NEW.run_id IS NULL OR NEW.run_version IS NULL)
BEGIN
  SELECT RAISE(ABORT, 'a terminal run row requires a run_id and a run_version');
END;
CREATE TRIGGER trg_run_terminal_key_update BEFORE UPDATE OF run_id, run_version, category, type ON session_events
WHEN OLD.category = 'runLifecycle'
  AND OLD.type IN ('agent.run.completed', 'agent.run.interrupted', 'agent.run.stopped', 'agent.run.failed')
  AND (NEW.run_id IS NOT OLD.run_id OR NEW.run_version IS NOT OLD.run_version OR NEW.category IS NOT OLD.category OR NEW.type IS NOT OLD.type)
BEGIN
  SELECT RAISE(ABORT, 'a terminal run row keeps its run_id, run_version, category and type');
END;
CREATE TRIGGER trg_run_terminal_key_promote BEFORE UPDATE OF category, type ON session_events
WHEN NOT (OLD.category = 'runLifecycle' AND OLD.type IN ('agent.run.completed', 'agent.run.interrupted', 'agent.run.stopped', 'agent.run.failed'))
  AND NEW.category = 'runLifecycle'
  AND NEW.type IN ('agent.run.completed', 'agent.run.interrupted', 'agent.run.stopped', 'agent.run.failed')
BEGIN
  SELECT RAISE(ABORT, 'a row cannot become a terminal run row by UPDATE; terminal rows are insert-only');
END;

-- The same trio guards idx_session_events_turn_end_once on (run_id, turn_number): a turn end's NULL run_id or turn_number
-- would pass the index, so the insert is refused, a committed turn end keeps its key, and no row becomes a turn end by UPDATE.
CREATE TRIGGER trg_turn_end_key_insert BEFORE INSERT ON session_events
WHEN NEW.category = 'runLifecycle'
  AND NEW.type IN ('agent.turn.completed', 'agent.turn.interrupted', 'agent.turn.failed')
  AND (NEW.run_id IS NULL OR NEW.turn_number IS NULL)
BEGIN
  SELECT RAISE(ABORT, 'a turn end row requires a run_id and a turn_number');
END;
CREATE TRIGGER trg_turn_end_key_update BEFORE UPDATE OF run_id, turn_number, category, type ON session_events
WHEN OLD.category = 'runLifecycle'
  AND OLD.type IN ('agent.turn.completed', 'agent.turn.interrupted', 'agent.turn.failed')
  AND (NEW.run_id IS NOT OLD.run_id OR NEW.turn_number IS NOT OLD.turn_number OR NEW.category IS NOT OLD.category OR NEW.type IS NOT OLD.type)
BEGIN
  SELECT RAISE(ABORT, 'a turn end row keeps its run_id, turn_number, category and type');
END;
CREATE TRIGGER trg_turn_end_key_promote BEFORE UPDATE OF category, type ON session_events
WHEN NOT (OLD.category = 'runLifecycle' AND OLD.type IN ('agent.turn.completed', 'agent.turn.interrupted', 'agent.turn.failed'))
  AND NEW.category = 'runLifecycle'
  AND NEW.type IN ('agent.turn.completed', 'agent.turn.interrupted', 'agent.turn.failed')
BEGIN
  SELECT RAISE(ABORT, 'a row cannot become a turn end row by UPDATE; turn end rows are insert-only');
END;

-- The same trio guards idx_session_events_turn_start_once on (run_id, turn_number): a turn start's NULL run_id or turn_number
-- would pass the index, so the insert is refused, a committed turn start keeps its key, and no row becomes a turn start by UPDATE.
CREATE TRIGGER trg_turn_start_key_insert BEFORE INSERT ON session_events
WHEN NEW.category = 'runLifecycle'
  AND NEW.type = 'agent.turn.started'
  AND (NEW.run_id IS NULL OR NEW.turn_number IS NULL)
BEGIN
  SELECT RAISE(ABORT, 'a turn start row requires a run_id and a turn_number');
END;
CREATE TRIGGER trg_turn_start_key_update BEFORE UPDATE OF run_id, turn_number, category, type ON session_events
WHEN OLD.category = 'runLifecycle'
  AND OLD.type = 'agent.turn.started'
  AND (NEW.run_id IS NOT OLD.run_id OR NEW.turn_number IS NOT OLD.turn_number OR NEW.category IS NOT OLD.category OR NEW.type IS NOT OLD.type)
BEGIN
  SELECT RAISE(ABORT, 'a turn start row keeps its run_id, turn_number, category and type');
END;
CREATE TRIGGER trg_turn_start_key_promote BEFORE UPDATE OF category, type ON session_events
WHEN NOT (OLD.category = 'runLifecycle' AND OLD.type = 'agent.turn.started')
  AND NEW.category = 'runLifecycle'
  AND NEW.type = 'agent.turn.started'
BEGIN
  SELECT RAISE(ABORT, 'a row cannot become a turn start row by UPDATE; turn start rows are insert-only');
END;
```

**Terminal-exactly-once backstop.** The `idx_session_events_run_terminal_once` partial unique index is the schema-level terminal-exactly-once backstop (Plan-004): a duplicate terminal `runLifecycle` row for the same `(run_id, run_version)` epoch fails loud with a `UNIQUE` violation; rows with a NULL `run_id` or `run_version` bypass it (SQLite NULL-distinctness), so the Plan-002 terminal emitter enforces the non-null-key precondition this index backstops. The run keys are real columns the append writes from the typed event, so the index, the triggers and the run reads (`idx_session_events_run`) read columns and no write parses its payload for them, and `STRICT` typing holds `run_id` to text and `run_version` to an integer, per the `RunId` string / any-run-progression-counter payload contract in [Spec-005 §Run Lifecycle](../../specs/005-session-event-taxonomy-and-audit-log.md#run-lifecycle-runlifecycle). The engine semantics this backstop relies on are load-bearing, and each is cited to the official SQLite documentation: [partial indexes](https://sqlite.org/partialindex.html) (the `WHERE category = 'runLifecycle' AND type IN (…)` filter), [UNIQUE-index enforcement](https://sqlite.org/lang_createindex.html#unique_indexes), [NULL-distinctness](https://sqlite.org/nulls.html) (two NULLs are distinct for UNIQUE purposes, so NULL-key rows bypass the constraint) and [STRICT tables](https://www.sqlite.org/stricttables.html). Beside it the schema carries the `trg_run_terminal_key_insert` / `trg_run_terminal_key_update` / `trg_run_terminal_key_promote` trigger trio — the projection-level CHECK-equivalent Spec-005's at-most-once-terminal-emission rule assigns to this schema work — which aborts terminal `runLifecycle` writes whose `run_id` or `run_version` is NULL. The INSERT leg closes the NULL-distinctness bypass the UNIQUE index cannot catch; the UPDATE leg (`BEFORE UPDATE OF run_id, run_version, category, type`, keyed off `OLD` so a row that WAS terminal cannot escape by mutation) aborts a **value-changing key rewrite** (`NEW` key `IS NOT` `OLD`, null-safe — an UPDATE rewriting `(R,7)` to another non-null pair would otherwise free the index entry for a duplicate terminal) and a **`category`/`type` de-scope** (flipping a terminal row out of the guarded set is the same escape). The promote leg closes the inverse escape: an UPDATE re-typing a non-terminal row INTO the guarded set is rejected outright — terminal rows are INSERT-only — so a null-keyed promotion cannot slip past the OLD-keyed update leg and the NULL-distinct UNIQUE index (Plan-004 schema work).

**Turn once backstops.** `idx_session_events_turn_end_once` holds a turn to one end: a second `agent.turn.completed`, `agent.turn.interrupted` or `agent.turn.failed` row for the same `(run_id, turn_number)` fails loud with a `UNIQUE` violation. The run engine's emission gate, keyed by run and turn number, drops a duplicate report before it reaches the write, and this index is the backstop behind it. A row with a NULL `run_id` or `turn_number` would pass the index, as a NULL run key would pass the terminal one, so the turn-end trio guards it as the terminal trio guards its index: `trg_turn_end_key_insert` refuses a turn-end insert missing either, `trg_turn_end_key_update` refuses an update that clears, rewrites or de-scopes a committed turn end's key, and `trg_turn_end_key_promote` refuses re-typing any other row into a turn end, so turn ends are insert-only. A turn end is the one row a run's log can take after the run's terminal row, a provider report that arrived late written once as that turn's end, so the terminal index does not cover it ([Spec-005 §Run Lifecycle](../../specs/005-session-event-taxonomy-and-audit-log.md#run-lifecycle-runlifecycle)). `idx_session_events_turn_start_once` holds a turn number to one start: the run engine numbers each `agent.turn.started` its run's newest start plus one, read inside the write, and a start that raced another to the same number is refused and numbered again. A row with a NULL `run_id` or `turn_number` would pass that index too, so the turn-start trio guards it the same way: `trg_turn_start_key_insert` refuses a turn-start insert missing either, `trg_turn_start_key_update` refuses an update that clears, rewrites or de-scopes a committed turn start's key, and `trg_turn_start_key_promote` refuses re-typing any other row into a turn start, so turn starts are insert-only.

**Content payload (machine-authored prose).** `content_payload` is the durable home for the prose the _machine_ side of a session produces — the agent message body, the reasoning-update body, tool-call arguments / result / error bodies, and a stopped command's provider summary. It exists because [ADR-027](../../decisions/027-canonical-transcript-is-authoritative.md) rules the daemon's canonical transcript authoritative for the content of a provider session, and a projection rebuilt from `session_events` can only be authoritative for content the rows actually hold. It holds machine-authored session work product ([Spec-020 §PII Data Map](../../specs/020-data-retention-export-and-deletion.md#pii-data-map)), stored plain like every other column. A body of 1 KiB or more is stored as one zstd stream at level 3, made of one frame per page of text (`PAGE_MAX_BYTES`), each frame cut at a character boundary and recording its decoded size and a checksum, so a part read decodes only the frames it covers; a smaller body is stored as its UTF-8 bytes. The payload records the encoding as `contentEncoding` and the body's whole UTF-8 length as `contentLength`, and every reader decodes through the daemon's one codec (`crates/sidekicks-store/src/events/content/codec.rs`), which treats a body that fails a frame's checksum or does not decode to exactly `contentLength` bytes of UTF-8 as damaged.

**Long bodies.** Unlike a person's message, `content_payload` admits machine-scale text: a tool result is routinely a file dump or a command's whole stdout. A body is kept whole, never truncated, refused or dropped, and a client fetches a long one on demand through the daemon's read rather than receiving it inside the event. Nothing removes a body in the background: a session's rows, bodies included, are kept until the person deletes the session with `Delete old data` ([Spec-005 §Event Compaction Policy](../../specs/005-session-event-taxonomy-and-audit-log.md#event-compaction-policy)).

**Purge.** Deleting a session deletes its rows outright, `content_payload` with them, with `secure_delete` on (§Pragmas), so the freed pages hold nothing readable.

**Relay disposition — the column stays on its machine.** `content_payload` is **never relayed**: the bytes stay on the machine that wrote them, and a linked device reads a body only through the daemon's read, paired with the event and never merged into `payload` ([Spec-005 §Agent Output](../../specs/005-session-event-taxonomy-and-audit-log.md#agent-output-agentoutput)).

**A second machine holding a body is unreachable in V1.** A session executes on exactly one bound machine ([Spec-027 §Required Behavior](../../specs/027-remote-control.md#required-behavior)), and every row in that session's log is authored by that machine. No other daemon holds a row of this session, so there is no projection anywhere that would show a body it does not hold.

## Session Snapshots (Plan-001, extended by Plans 004, 012)

```sql
-- Owner: Plan-001 | Extended by: Plan-004, Plan-012
CREATE TABLE session_snapshots (
  id                    TEXT PRIMARY KEY,
  session_id            TEXT NOT NULL,
  as_of_sequence        INTEGER NOT NULL,           -- snapshot reflects events up to this sequence (projection-cursor state)
  state_blob            BLOB NOT NULL,              -- serialized session state
  created_at            TEXT NOT NULL,
  FOREIGN KEY (session_id, as_of_sequence) REFERENCES session_events(session_id, sequence)
) STRICT;

CREATE INDEX idx_session_snapshots_session ON session_snapshots(session_id, as_of_sequence);
```

---

## Runs (Plan-002)

The run's state is event-sourced: each `agent.run.*` state change, and each applied or degraded intervention, writes this row in the same write as its event, so the row always equals a rebuild from the log. It is the read `getRun` answers from, and the row a state change's guarded swap moves.

```sql
-- Owner: Plan-002
CREATE TABLE runs (
  run_id         TEXT NOT NULL PRIMARY KEY,
  session_id     TEXT NOT NULL,
  parent_run_id  TEXT,                          -- NULL on a lead run, Claude Code's staged review among them, which runs in a process of its own
  reached_by     TEXT                           -- how a child run was reached; NULL on a lead run
                 CHECK(reached_by IS NULL
                   OR reached_by IN ('providerSubagent', 'bridgeRun', 'workflowStep')),
  state          TEXT NOT NULL
    CHECK(state IN ('queued', 'starting', 'running', 'waitingForApproval', 'waitingForInput',
                    'pausing', 'paused', 'completed', 'interrupted', 'stopped', 'failed')),
  run_version    INTEGER NOT NULL CHECK(run_version >= 0)  -- counts every progression (Plan-002 D-002-1)
) STRICT;

CREATE INDEX idx_runs_session ON runs(session_id);
CREATE INDEX idx_runs_parent ON runs(parent_run_id) WHERE parent_run_id IS NOT NULL;
CREATE INDEX idx_runs_live ON runs(state)               -- the runs a restart settles
  WHERE state NOT IN ('completed', 'interrupted', 'stopped', 'failed');
```

## Queue and Intervention Tables (Plan-002)

```sql
-- Owner: Plan-002
CREATE TABLE queue_items (
  id              TEXT PRIMARY KEY,
  session_id      TEXT NOT NULL,
  state           TEXT NOT NULL DEFAULT 'queued'
                  CHECK(state IN ('queued', 'admitted', 'superseded', 'canceled', 'notDelivered', 'handedBack')),
  not_delivered_reason TEXT                    -- why a notDelivered item was not delivered: it waited past the
                  CHECK(not_delivered_reason IN ('timedOut', 'failed', 'refusedByHook', 'notCompacted')),  -- daemon's own delivery timeout (a message only), its delivery failed outright, the person's prompt hook refused it once handed, or a held compaction was refused or failed
  not_delivered_words TEXT,                   -- the hook's own words on a refusedByHook item, or the provider's own words on a failed one, each where it gave any
  not_compacted   TEXT,                       -- JSON: the held compaction's own refusal or failure, exactly on a notCompacted item
  not_delivered_cause TEXT CHECK(not_delivered_cause IN ('startFailed', 'continueFailed', 'handFailed', 'notReturned', 'runStopped', 'compactionCallFailed', 'providerRecordUnreadable')),  -- why a failed item's delivery failed, present exactly on a failed item
  handed_back_reason TEXT CHECK(handed_back_reason IN ('contextWindowExceeded', 'messageTooLarge')),  -- why the provider refused a handedBack item: its turn passed the context window, or the message alone the provider's own limit
  handed_back_length TEXT,                    -- JSON: the provider's limit and the message's length, exactly on a messageTooLarge item
  payload         TEXT NOT NULL DEFAULT '{}', -- JSON: context, metadata, identifiers, and the item's
                                              -- body, a person's send or an orchestration-authored
                                              -- prompt (a workflow step's input, an orchestrated
                                              -- child-run prompt), as plain text (Plan-002 T1.4,
                                              -- Spec-003). Every drain-selection field is its own
                                              -- column (state, target_run_id, session_id,
                                              -- child_handle, position).
  target_run_id   TEXT,                       -- the run a user message is delivered into; NULL on an
                                              -- orchestration-authored item, which is admitted as a new run
  device_id       TEXT,                       -- the device a person's message came from (the machine's own
                                              -- screen or a linked device's channel), found from the
                                              -- connection at acceptance; NULL on an orchestration-authored
                                              -- item, the system's own (Queue And Intervention Model)
  child_handle    TEXT,                       -- the child whose queue holds the item, the handle the queue
                                              -- verbs name it by; NULL on the lead's queue
  position        INTEGER NOT NULL CHECK(position >= 0),  -- the item's place in its queue's order, lowest
                                              -- first: send order until agent.queueItem.reorder replaces it, and an
                                              -- edit takes the place of the item it supersedes
  client_idempotency_key TEXT,                -- the send's own key, so a retried send returns the saved item;
                                              -- NULL on an orchestration-authored item
  send_now_id     TEXT,                       -- the mark of the `Send now` in force that handed the item ahead
                                              -- of what its provider held: the id its answer carries; NULL on
                                              -- every other item, and once a later order moves the item off
                                              -- first place
  created_at      TEXT NOT NULL,
  updated_at      TEXT NOT NULL,
  CHECK((state = 'notDelivered') = (not_delivered_reason IS NOT NULL)),  -- a notDelivered item always says why
  CHECK(not_delivered_words IS NULL OR not_delivered_reason IN ('refusedByHook', 'failed')),  -- only a hook's refusal or a failed delivery carries words, and one given none carries none
  CHECK((not_delivered_reason IS 'notCompacted') = (not_compacted IS NOT NULL)),  -- only a compaction's end carries its answer
  CHECK((state = 'handedBack') = (handed_back_reason IS NOT NULL)), CHECK((handed_back_reason IS 'messageTooLarge') = (handed_back_length IS NOT NULL)),  -- a handedBack item always says why; only a too-large one carries the length
  UNIQUE(session_id, client_idempotency_key)  -- SQLite treats each NULL as distinct, so only sends dedupe
) STRICT;

CREATE INDEX idx_queue_items_session_state ON queue_items(session_id, state);
CREATE INDEX idx_queue_items_target_run ON queue_items(target_run_id) WHERE target_run_id IS NOT NULL;

-- Owner: Plan-002
-- Each key a person's `Send now` spent on a run, with the message it handed and the id its first
-- answer carried, kept for the run's life whatever later becomes of the message's mark, so a
-- retried `Send now` answers what the first did (Spec-003 §Design Decisions).
CREATE TABLE send_now_requests (
  target_run_id          TEXT NOT NULL,       -- the run the `Send now` was sent on
  client_idempotency_key TEXT NOT NULL,       -- the requester's own key
  queue_item_id          TEXT NOT NULL,       -- the message it handed
  intervention_id        TEXT NOT NULL,       -- the id its first answer carried
  created_at             TEXT NOT NULL,
  PRIMARY KEY (target_run_id, client_idempotency_key)  -- one record per key on a run
) STRICT, WITHOUT ROWID;

-- Owner: Plan-002 (rejection_reason) | Extended by: Spec-004 (client_idempotency_key intervention dedupe)
CREATE TABLE interventions (
  id                     TEXT PRIMARY KEY,
  target_run_id          TEXT NOT NULL,
  type                   TEXT NOT NULL
                         CHECK(type IN ('interrupt', 'fasterModelRetry')),
  state                  TEXT NOT NULL DEFAULT 'requested'
                         CHECK(state IN ('requested', 'accepted', 'applied', 'rejected', 'degraded', 'expired', 'failed')),
  payload                TEXT NOT NULL DEFAULT '{}', -- JSON: the request's own fields, as plain text — a person's interrupt's `pending`, `deliverFirst` and optional `reason`, the daemon's own stop's `limit` (`stepLimit`, `spendLimit` or `tokenLimit`) and `turnNumber` (the turn it cut, where it cut one; such a row marks that turn as cut only while it is `requested`, `accepted`, `applied` or `degraded`, and never takes `rejected` or `expired`, which are a person's row's outcomes), a faster-model retry's `expectedTurnId` and `model`. A message the person sends mid-turn is a queue send, so its words sit on `queue_items.payload`, never here (Spec-003 §Required Behavior)
  expected_run_version   INTEGER NOT NULL,           -- MANDATORY fail-closed comparand (Spec-003 §Interfaces And Contracts / Plan-002 D-002-2)
  client_idempotency_key TEXT NOT NULL,              -- MANDATORY requester-generated UUID (a client's, or the daemon's own for its own stop); return-or-conflict intervention dedupe (Spec-004 §Required Behavior)
  device_id              TEXT,                       -- the device the intervention came from (the machine's own screen or a linked device's channel), found from the connection at acceptance; NULL means the daemon's own stop (Queue And Intervention Model)
  rejection_reason       TEXT,                       -- machine-readable rejected cause (provider.capability.unsupported foremost) — durable across a retry: the reply carries no result, so a retry that returns the saved reply reconstructs rejectionReason from this column (Plan-002 T1.4/T3.13)
  fallback_action        TEXT,                       -- the fallback a degraded intervention took; NULL in every other state
  failure_reason         TEXT,                       -- what a failed dispatch threw (a daemon error's code, else its message), the restart that kept it from completing, or the run's end and continue that kept it from being sent, so a retry's saved reply carries the same failureReason; NULL in every other state
  created_at             TEXT NOT NULL,
  resolved_at            TEXT,
  UNIQUE(target_run_id, client_idempotency_key)      -- identical retry returns the saved result; key reuse with a differing payload rejects as agent.intervention.idempotencyConflict (Spec-003 §Interfaces And Contracts) — distinct grain from command_receipts.command_id (per-command crash-recovery dedupe)
) STRICT;

CREATE INDEX idx_interventions_run ON interventions(target_run_id);
CREATE INDEX idx_interventions_state ON interventions(state) WHERE state IN ('requested', 'accepted');

-- ---------------------------------------------------------------------------
-- Command receipts.
-- ---------------------------------------------------------------------------
CREATE TABLE command_receipts (
  id                   TEXT PRIMARY KEY,
  command_id           TEXT NOT NULL UNIQUE,      -- the client-supplied idempotency key
  run_id               TEXT NOT NULL,
  status               TEXT NOT NULL CHECK(status IN ('accepted', 'completed', 'failed', 'unknown')),
  -- started_at is set in the write that records the command, and completed_at by its end's write.
  -- Started and not completed is in flight.
  started_at           TEXT,
  completed_at         TEXT,
  -- The receiver-generated task id from a task-augmented call's acceptance, the one handle the
  -- call is resumed by after a restart. NULL until the acceptance is stored; a call a restart
  -- finds with no handle is never run again, and its run goes on, told the outcome is unknown.
  -- Untrusted peer output, bounded in code points.
  mcp_task_id          TEXT
                       CHECK(mcp_task_id IS NULL OR (length(mcp_task_id) > 0
                         AND length(mcp_task_id) <= 256
                         AND instr(mcp_task_id, char(0)) = 0)),
  -- The task's protocol generation, set exactly when mcp_task_id is and in the same statement,
  -- since a task is resumed by its generation.
  mcp_task_generation  TEXT CHECK(mcp_task_generation IN ('v1', 'v2')),
  -- The name of the server the task was accepted on; a resume reaches only that server.
  mcp_server_name      TEXT,
  -- Which server the task was accepted on, by its endpoint, 'address:' then the server address
  -- digest for a server at an address; a resume reaches only that server.
  mcp_server_endpoint  TEXT CHECK(mcp_server_endpoint IS NULL
                         OR mcp_server_endpoint = 'stdio'
                         OR mcp_server_endpoint GLOB 'address:[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'),
  -- 1 once the call moved to the background, so its result is owed a delivery.
  backgrounded         INTEGER NOT NULL DEFAULT 0 CHECK(backgrounded IN (0, 1)),
  -- 1 once a backgrounded call's result has reached the conversation, so a result that arrives
  -- after a restart is delivered once; only a backgrounded call's result is owed a delivery.
  delivered            INTEGER NOT NULL DEFAULT 0 CHECK(delivered IN (0, 1)),
  created_at           TEXT NOT NULL,
  -- The task's handle, generation, server name and endpoint are set together or NULL together.
  CHECK((mcp_task_id IS NULL) = (mcp_task_generation IS NULL)
    AND (mcp_task_id IS NULL) = (mcp_server_name IS NULL)
    AND (mcp_task_id IS NULL) = (mcp_server_endpoint IS NULL)),
  CHECK(delivered <= backgrounded)
) STRICT;

CREATE INDEX idx_command_receipts_run ON command_receipts(run_id);
-- The in-flight receipts the restart's sweep reads.
CREATE INDEX idx_command_receipts_inflight ON command_receipts(run_id)
  WHERE started_at IS NOT NULL AND completed_at IS NULL;
```

---

## Driver and Runtime Binding Tables (Plan-003)

```sql
-- Owner: Plan-003 | Extended by: Plan-012 (recovery-aware persistence)
-- Provider-output defense-in-depth CHECK constraints (Plan-003 T2.1): contract_version and
-- resume_handle are provider-declared strings persisted at the write seam. The
-- DB CHECK layer bounds the SQLite-expressible part (length + NUL-rejection);
-- semver-shape validation is NOT expressible as a pure-SQLite CHECK and is
-- enforced at the write seam's garde check (T2.2 runtime_bindings) using the
-- `semver` crate. The 4096/64 length literals are the canonical bounds the T2.2 write-path guard reuses.
CREATE TABLE runtime_bindings (
  id                  TEXT PRIMARY KEY,
  run_id              TEXT NOT NULL,
  provider_name         TEXT NOT NULL,            -- e.g. 'claude', 'codex'
  contract_version    TEXT NOT NULL             -- canonical, identifying semver of driver contract (build metadata rejected by the T2.2 write-path garde check)
                      CHECK (length(contract_version) > 0 AND length(contract_version) <= 64 AND instr(contract_version, char(0)) = 0),
  cli_version_raw     TEXT NOT NULL             -- the provider-printed CLI version verbatim (`rawVersion`), captured at every binding write (Spec-004 §Required Behavior `cliVersion` report)
                      CHECK (length(cli_version_raw) > 0 AND length(cli_version_raw) <= 128 AND instr(cli_version_raw, char(0)) = 0),
  cli_version_semver  TEXT                      -- the parsed form (`parsedVersion`); NULL where the printed version does not parse. Recorded and shown, never compared: no build is refused or called too old, parsed or not
                      CHECK (cli_version_semver IS NULL OR (length(cli_version_semver) > 0 AND length(cli_version_semver) <= 64 AND instr(cli_version_semver, char(0)) = 0)),
  resume_handle       TEXT                      -- provider-owned opaque handle
                      CHECK (resume_handle IS NULL OR (length(resume_handle) > 0 AND length(resume_handle) <= 4096 AND instr(resume_handle, char(0)) = 0)),
  spawn_config        TEXT NOT NULL DEFAULT '{}', -- JSON: daemon-owned record of the spawn-bound configuration realized at process spawn (executionPosture / callbackTools / outputSchema plus providerAccountId, maxStepsPerTurn and resolvedExecutablePath — each valued by Plan-003 T3.45 / T3.18 / T3.23); written at every spawn — the durable source recovery re-reads to reconstruct ResumeSessionParams' data legs without the original client request (function legs re-injected fresh, never stored). Daemon-constructed, so no provider-string CHECK — same trust class as runtime_metadata below
  runtime_metadata    TEXT NOT NULL DEFAULT '{}', -- JSON: provider-specific recovery data
  reported_tool_servers TEXT,                   -- JSON: the tool servers the binding's process last reported, each name, status and failure reason, which a session with no process lists; written only by a driver whose switch of a tool server is the project's, NULL for every other driver's binding and until the process first reports
  created_at          TEXT NOT NULL,
  updated_at          TEXT NOT NULL
) STRICT;

CREATE INDEX idx_runtime_bindings_run ON runtime_bindings(run_id);

-- Owner: Plan-003
-- Each conversation a session left on its provider: the one a fork moved it off,
-- or the one a daemon restart's resume forked away from. Written in the same
-- write as the binding's new resume_handle. The whole-session purge deletes every
-- row's conversation: a Codex conversation through the service's own
-- `thread/delete` once the thread is unloaded, a Claude Code transcript from the
-- account's config folder.
CREATE TABLE left_conversations (
  session_id           TEXT NOT NULL,
  provider_name          TEXT NOT NULL,           -- 'claude' or 'codex'
  provider_account_id  TEXT NOT NULL,           -- the account the conversation ran on
  conversation_id      TEXT NOT NULL            -- provider-owned, bounded as resume_handle is
                       CHECK (length(conversation_id) > 0 AND length(conversation_id) <= 4096 AND instr(conversation_id, char(0)) = 0),
  left_at              TEXT NOT NULL,
  runtime_metadata     TEXT NOT NULL DEFAULT '{}', -- JSON: the left leg's own recovery data, which each writer passes in; never copied from the binding row
  PRIMARY KEY (provider_name, conversation_id)
) STRICT;

CREATE INDEX idx_left_conversations_session ON left_conversations(session_id);

-- Owner: Plan-003
CREATE TABLE driver_capabilities (
  provider_name       TEXT NOT NULL,
  capability_flag   TEXT NOT NULL
                    CHECK(capability_flag IN (
                      'resume', 'steer', 'interactiveRequests', 'mcp',
                      'toolCalls', 'reasoningStream', 'modelMutation',
                      'structuredOutput', 'rollback', 'sessionFork', 'sessionGoals',
                      'callbackTools', 'subagents', 'contextCompaction',
                      'providerCommands', 'outputSpeed'
                    )),
  supported         INTEGER NOT NULL DEFAULT 0
                    CHECK(supported IN (0, 1)),
                    -- The capability_flag CHECK lists every flag the capability union declares. Every provider_name holds one
                    -- row per flag, supported=0 where the driver does not declare it (undeclared = unsupported,
                    -- I-003-2), because the hydrator's exact-cardinality guard refuses a cache whose row count
                    -- differs from the union's.
  refreshed_at      TEXT NOT NULL,
  PRIMARY KEY (provider_name, capability_flag)
) STRICT;

-- Owner: Plan-003
-- Per-tool metadata, cached so Settings › MCP servers shows each tool's declared idempotency_class
-- without round-tripping the driver; recovery never branches on it (Spec-004 §Required Behavior). Normalized per-tool rows
-- mirror the per-flag-row shape of driver_capabilities.
CREATE TABLE driver_tools (
  provider_name        TEXT NOT NULL,
  tool_name          TEXT NOT NULL,
  idempotency_class  TEXT NOT NULL
                     CHECK(idempotency_class IN (
                       'idempotent', 'compensable', 'manualReconcileOnly'
                     )),
  description        TEXT,
  refreshed_at       TEXT NOT NULL,
  PRIMARY KEY (provider_name, tool_name)
) STRICT;

-- Owner: Plan-003
-- Per-driver capability-contract metadata. The capability cache is keyed by provider_name
-- (driver_capabilities + driver_tools are per-driver children); this parent row holds the
-- single per-driver contract_version so cold-start hydration can reconstruct
-- GetCapabilitiesResult = { capabilities: { flags, contractVersion }, tools } WITHOUT
-- round-tripping the driver (Spec-004 §Recovery Consequences cache-as-source-of-truth). Distinct from
-- runtime_bindings.contract_version, which records the version bound to a specific run.
-- Provider-output defense-in-depth CHECK (Plan-003 T2.1): `contract_version`
-- mirrors the `runtime_bindings.contract_version` bound (length + NUL-rejection,
-- 64-char ceiling). Semver-shape validation lives at the T2.4 write-path garde
-- check (the `semver` crate) — not expressible as a pure-SQLite CHECK.
-- `contract_version` is a CANONICAL, IDENTIFYING semver string: build metadata
-- (SemVer §10, non-identifying) is rejected by the T2.4 write-path garde check, so
-- two byte-different strings can never denote the same contract version (which
-- would otherwise report a changed capability snapshot on a non-change).
CREATE TABLE driver_contract_meta (
  provider_name         TEXT PRIMARY KEY,
  contract_version    TEXT NOT NULL             -- canonical, identifying semver of the driver's advertised capability contract (build metadata rejected by the T2.4 write-path garde check)
                      CHECK (length(contract_version) > 0 AND length(contract_version) <= 64 AND instr(contract_version, char(0)) = 0),
  cli_version_raw     TEXT                      -- cached `cliVersion.rawVersion` from the last capability refresh (Spec-004 §Required Behavior); NULL until the first refresh writes it
                      CHECK (cli_version_raw IS NULL OR (length(cli_version_raw) > 0 AND length(cli_version_raw) <= 128 AND instr(cli_version_raw, char(0)) = 0)),
  cli_version_semver  TEXT                      -- cached `cliVersion.parsedVersion`; NULL where the printed version does not parse. Cold-start hydration MUST treat a NULL `cli_version_raw` as a cache miss and refresh from the driver — the required `GetCapabilitiesResult.cliVersion` is never fabricated from cache
                      CHECK ((cli_version_raw IS NOT NULL OR cli_version_semver IS NULL) AND (cli_version_semver IS NULL OR (length(cli_version_semver) > 0 AND length(cli_version_semver) <= 64 AND instr(cli_version_semver, char(0)) = 0))),
  refreshed_at        TEXT NOT NULL             -- last contract-meta write: every capability-refresh write, plus the eventless cli_version pair-only currency refresh, so it may lead driver_capabilities.refreshed_at
) STRICT;
```

The build-metadata rejection above is grounded in the SemVer specification itself: per [Semantic Versioning 2.0.0 §10](https://semver.org/#spec-item-10), "Build metadata MUST be ignored when determining version precedence. Thus two versions that differ only in the build metadata, have the same precedence." Because `1.2.3+build.5` and `1.2.3+build.6` denote the SAME contract version under that precedence rule, persisting them as byte-distinct `contract_version` strings would let a non-change masquerade as a change. The shared write-path garde check (`assertValidContractVersion`, invoked from both the T2.2 `runtime_bindings` and T2.4 `driver_contract_meta` write paths) therefore REJECTS — rather than strips/normalizes — any value carrying build metadata, keeping the stored value byte-identical to what was validated and both `contract_version` columns canonical-identifying.

**Cloud tasks.** `cloud_tasks` holds one row per task a session sent to its provider's own cloud (`cloud.task.start`), read by `cloud.task.subscribe` and `cloud.task.read`. Each row belongs to its session and records the task's state exactly as the provider last reported it, never a state the daemon inferred: on Codex `pending`, `ready`, `applied` or `error`, and on Claude Code `submitted` for the task's whole life, because Claude Code's command line reports no later state. The row keeps the submitting account, session, message id and time. Until the provider first lists a submitted task, `submission` holds the label, attempts, address and provider. The first report replaces it with `work`, the latest report and any bring-back result, including the checkpoint id Undo uses. A complete file restore clears the local result. Generated columns expose the state and the environment label, from which [Plan-003](../../plans/003-provider-driver-contract-and-capabilities.md) T3.31 reads the project's last Codex environment back. [Spec-004](../../specs/004-provider-driver-contract-and-capabilities.md) owns the row's columns.

**Compaction calibrations.** `compaction_calibrations` holds, for each provider build, model and context window, the token count at which the provider compacts a conversation, as the daemon's calibration run measured it ([Plan-010](../../plans/010-transcript-and-reasoning.md) T3.7). The context ring's top stop reads it; where no row exists the stop falls back to the design's buffer. Each row names the digest of the model catalog it was measured against, and a row is read only for the build's version and the catalog's current digest, so a build or a catalog that changed, the daemon's own downtime included, is measured again before its stop is read; the new measurement replaces the row.

```sql
-- One row per provider build, model and window; the version is the build's own printed text.
CREATE TABLE compaction_calibrations (
  provider                 TEXT NOT NULL,
  provider_version         TEXT NOT NULL,
  model_id                 TEXT NOT NULL,
  window_tokens            INTEGER NOT NULL CHECK (window_tokens >= 1),
  catalog_digest           TEXT NOT NULL,
  compaction_limit_tokens  INTEGER NOT NULL CHECK (compaction_limit_tokens >= 1),
  measured_at              TEXT NOT NULL,
  PRIMARY KEY (provider, provider_version, model_id, window_tokens)
) STRICT;
```

**Kept schedules.** `session_kept_schedules` holds, for each session, the timed fires its provider keeps as the provider last reported them: a one-shot wake-up or job by the instant it fires, a recurring job by its five-field schedule in local time, its next run where the provider gave one, and when it expires, where the provider named an expiry, so a restart never resumes the session for a job that has passed it; a recurring job with no expiry is kept until it is deleted or the provider stops listing it; and each job's provider id is kept beside it, so the restarted daemon still knows the job by it ([Plan-001](../../plans/001-session-core.md) T6.12). The list is replaced whole whenever the fires the driver keeps change, and read again at each check, before a sleep and at the daemon's stop, just before its drivers shut down, and replaced when it differs; a wake-up comes from its own result, never from the provider's job list, and a job list with an entry that does not read changes no row. The daemon's start reads only the rows of sessions neither closed nor being deleted, a row that does not read logged and left out, its session's rows written again; it queues the resume of each sleeping session with a live recurring job, two bringing their processes up at a time, a person's message or a held session taking no place in that queue, and wakes another for its one-shot job, never for a stored wake-up, which carries no job id and which a resume never brings back; a resume for a recurring job that fails is tried again at a later five-minute check, each wait twice the one before, up to an hour, and a resume the driver defers, every run in progress waiting on the person, pausing or stopping, is no failure: it is tried once more at once, the deferral having settled each pausing or stopping run, and a second deferral waits for the person's answer, which wakes the session, or for a change in the session's live runs, the person stopping the held run among them, after which the next check resumes it. A session's close deletes its rows through the idle sleep, and so does its purge; the daemon's start deletes every row whose session is closed, being deleted or gone, so a crash before that delete never resumes a closed session.

```sql
-- One row per kept fire; exactly one of fires_at and cron is set.
CREATE TABLE session_kept_schedules (
  session_id    TEXT NOT NULL,
  position      INTEGER NOT NULL CHECK (position >= 0),
  job_id        TEXT,
  fires_at      TEXT,
  cron          TEXT,
  next_fire_at  TEXT,
  expires_at    TEXT,
  CHECK ((fires_at IS NULL) <> (cron IS NULL)),
  CHECK (cron IS NOT NULL OR next_fire_at IS NULL),
  CHECK (cron IS NOT NULL OR expires_at IS NULL),
  PRIMARY KEY (session_id, position)
) STRICT;
```

---

## Daemon Configuration (Plan-005)

The service's machine-wide configuration and its two retention bounds, read by the daemon's own modules and changed over the wire only through `daemon.config.read`, `daemon.config.update`, `daemon.retention.read` and `daemon.retention.update` ([Plan-005](../../plans/005-local-ipc-and-daemon-control.md) T-005r-1-9 and T-005r-1-10). A `NULL` is the setting's own unbounded state: `No limit`, `Never ask`, `Unlimited` or no cap. The row is written whole when the store is created: the listener port starts at the daemon's one default constant ([Workflow Graph Model §Entry node and the V1 trigger surface (SA-34)](../../domain/workflow-graph-model.md#entry-node-and-the-v1-trigger-surface-sa-34)), and every other column at its default or `NULL`.

```sql
-- Owner: Plan-005
-- One row, written whole when the store is created; each update changes one value.
CREATE TABLE daemon_configuration (
  singleton                      INTEGER PRIMARY KEY CHECK (singleton = 1),
  keep_diagnostic_logs_days      INTEGER NOT NULL DEFAULT 7 CHECK (keep_diagnostic_logs_days >= 1),
  keep_sessions_days             INTEGER NOT NULL DEFAULT 90 CHECK (keep_sessions_days >= 1),
  -- Created at the daemon's one default listener port, a constant chosen from a range no common
  -- developer tool uses, never a free port picked when the row is written.
  workflow_listener_port         INTEGER NOT NULL CHECK (workflow_listener_port BETWEEN 1 AND 65535),
  run_time_limit_minutes         INTEGER CHECK (run_time_limit_minutes IN (30, 60, 240, 720, 1440)),
  workflow_chain_ask_after_runs  INTEGER DEFAULT 100
                                 CHECK (workflow_chain_ask_after_runs IN (25, 100, 500, 2000)),
  max_steps_per_turn             INTEGER CHECK (max_steps_per_turn >= 1),
  spend_limit_usd_micros         INTEGER CHECK (spend_limit_usd_micros >= 0),
  tokens_per_run                 INTEGER CHECK (tokens_per_run >= 1),
  tool_memory_cap_bytes          INTEGER CHECK (tool_memory_cap_bytes >= 1),
  package_cache_limit_bytes      INTEGER CHECK (package_cache_limit_bytes >= 1),
  record_traces                  INTEGER NOT NULL DEFAULT 0 CHECK (record_traces IN (0, 1)),
  record_provider_messages       INTEGER NOT NULL DEFAULT 0 CHECK (record_provider_messages IN (0, 1))
) STRICT;
```

---

## Artifact Tables (Plan-011)

```sql
-- Owner: Plan-011
CREATE TABLE artifact_manifests (
  id                 TEXT PRIMARY KEY,             -- UUIDv7, minted by the daemon
  session_id         TEXT NOT NULL,
  run_id             TEXT,
  -- The device the request that made it came from; NULL for an artifact the daemon produced.
  created_by         TEXT,
  -- A client's publish's own key, so a resent publish answers this manifest; NULL otherwise.
  client_idempotency_key TEXT,
  artifact_type      TEXT NOT NULL
                     CHECK(artifact_type IN ('file', 'diff', 'summary', 'log', 'design',
                                             'workflowOutput')),
  content_hash       TEXT NOT NULL,                -- the payload's SHA-256, 'sha256:<hex>'
  size_bytes         INTEGER NOT NULL,             -- the payload's length, measured by the daemon
  metadata           TEXT NOT NULL DEFAULT '{}',   -- JSON: the file name and the media type
  -- A chat's file or folder: its path in the chat folder; NULL for every other artifact.
  workspace_path     TEXT,
  -- The chat folder's managed mount the path lies in, whichever chat holding it wrote the path;
  -- NULL for every other artifact. No foreign key, as on session_id, so the folder's last purge
  -- removes its rows in its own order.
  repo_mount_id      TEXT,
  -- Counts from 1 within (repo_mount_id, workspace_path); 1 for every other artifact.
  version_number     INTEGER NOT NULL DEFAULT 1 CHECK(version_number >= 1),
  plan_id            TEXT,                         -- the plan record whose text this is; NULL otherwise
  -- A PDF's first page drawn as a picture: the PDF's manifest; NULL for every other artifact.
  first_page_of      TEXT REFERENCES artifact_manifests(id),
  page_count         INTEGER CHECK(page_count >= 1), -- the PDF's, set with first_page_of
  created_at         TEXT NOT NULL,                -- RFC 3339 UTC, ms precision
  CHECK ((workspace_path IS NULL) = (repo_mount_id IS NULL)),
  CHECK ((first_page_of IS NULL) = (page_count IS NULL))
) STRICT;

CREATE INDEX idx_artifact_manifests_session ON artifact_manifests(session_id);
CREATE INDEX idx_artifact_manifests_run ON artifact_manifests(run_id) WHERE run_id IS NOT NULL;
CREATE INDEX idx_artifact_manifests_hash ON artifact_manifests(content_hash);
-- SQLite treats each NULL as distinct, so only a client's publishes dedupe.
CREATE UNIQUE INDEX idx_artifact_manifests_client_idempotency_key
  ON artifact_manifests(session_id, client_idempotency_key);
-- A chat folder path's versions, and the next version's number counted on a write.
CREATE UNIQUE INDEX idx_artifact_manifests_path_version
  ON artifact_manifests(repo_mount_id, workspace_path, version_number)
  WHERE workspace_path IS NOT NULL;
CREATE INDEX idx_artifact_manifests_plan ON artifact_manifests(plan_id) WHERE plan_id IS NOT NULL;
-- A PDF's one first-page picture.
CREATE UNIQUE INDEX idx_artifact_manifests_first_page_of ON artifact_manifests(first_page_of)
  WHERE first_page_of IS NOT NULL;

-- Owner: Plan-011
-- Where a manifest's payload is stored. Written in the manifest's own transaction, after it.
CREATE TABLE artifact_payload_refs (
  id              TEXT PRIMARY KEY,
  manifest_id     TEXT NOT NULL REFERENCES artifact_manifests(id),
  storage_path    TEXT NOT NULL,                  -- the content store's key
  media_type      TEXT NOT NULL,                  -- read from the payload's bytes
  size_bytes      INTEGER NOT NULL,
  pixel_width     INTEGER,                        -- read from a picture's header at ingest, EXIF
  pixel_height    INTEGER,                        -- orientation applied; NULL unless the bytes are a picture
  created_at      TEXT NOT NULL                   -- RFC 3339 UTC, ms precision
) STRICT;

CREATE INDEX idx_artifact_payload_refs_manifest ON artifact_payload_refs(manifest_id);
-- How many references name a storage key is counted on every reclaim decision.
CREATE INDEX idx_artifact_payload_refs_storage_path ON artifact_payload_refs(storage_path);
```

> **The OCI manifest envelope.** `artifact_manifests.size_bytes` (OCI manifest-descriptor `size`) realizes the OCI envelope per D-011-1. An artifact is never changed in place: no manifest or payload-ref row is ever updated. A chat's file or folder is the group of manifests sharing `(session_id, workspace_path)`, each write a new manifest with the group's next `version_number`; a folder is one manifest at its creation, of media type `inode/directory` over the empty payload, so it keeps both `NOT NULL` columns. A plan is one manifest per `plan.proposed`, `plan_id` set, and its word lives on the plan record (`plans`, §Approval Tables), which the list joins; a fresh session's seed plan is a second manifest in that session over the same bytes. **`content_hash`/`size_bytes` are `NOT NULL`:** a content-addressed manifest's `digest` is intrinsic to its identity (I-011-1), and each producer (Plan-011 Task 2 `artifact.ingest.*`, Task 3 ArtifactPublish) computes the SHA-256 + byte length from its own payload and inserts its manifest with both columns set in the same transaction as the payload-ref — the two are independent producers, each writing its own manifest (so the `artifactId` `artifact.ingest.*` returns resolves from the ingest-written manifest, not a later publish), so neither is ever NULL and no payload-less manifest is ever read — this is 1:1 with the **required** `digest`/`size` fields on the `ArtifactManifest` wire shape ([api-payload-contracts.md](../contracts/api-payload-contracts.md)). The file name lives in `metadata`, which the wire carries as `ArtifactManifest.metadata`.

---

## Approval Tables (Plan-009)

The canonical approval categories: `toolExecution`, `fileWrite`, `networkAccess`, `destructiveGit`, `gate`. A plan, a question and a tool server's own MCP elicitation are not approvals: a plan is one `plan.proposed` record answered by `plan.resolve`, and a question or elicitation is one `question.asked` record answered by `question.resolve`, outside the approval pipeline. Codex's own approval of a tool-server call, an elicitation marked `_meta.codex_approval_kind: "mcp_tool_call"`, is a `toolExecution` approval.

```sql
-- Owner: Plan-009 (D-009-2)
CREATE TABLE approval_requests (
  id                    TEXT PRIMARY KEY,
  session_id            TEXT NOT NULL,        -- owning session (Spec-010 §Required Behavior; Spec-005 §Approval Flow payload; projection key);
                                              -- event-sourced session id (no FK, matching session_id columns elsewhere)
  -- What holds the ask open (approval.requested.holder): the agent run whose action it gates, or a
  -- workflow wait, named by its workflow run, its wait id and, for an approval step, the step's node;
  -- a chain's question names no node. No REFERENCES: run state and the workflow's records are
  -- event-sourced (ADR-016; interventions precedent)
  run_id                TEXT,
  workflow_run_id       TEXT,
  wait_id               TEXT,
  node_id               TEXT,
  requested_by          TEXT NOT NULL,        -- requester actor (the agent's actor id, or the device a person's request came from; Spec-010 §Required Behavior)
  category              TEXT NOT NULL
                        CHECK(category IN (
                          'toolExecution', 'fileWrite', 'networkAccess', 'destructiveGit',
                          'gate'                                                  -- mirrors Spec-010 canonical enum
                        )),
  scope                 TEXT NOT NULL,        -- requested scope descriptor
  resource_descriptor   TEXT NOT NULL DEFAULT '{}', -- target resource details (JSON; Spec-010 §Interfaces And Contracts, 'must include')
  ask_id                TEXT,                 -- originating provider permission ask's askId, set iff the request was
                                              -- minted by the CP-009-5 permission-ask normalizer; rebuilt from
                                              -- approval.requested.askId on rebuild (D-009-6/D-009-7) so outcome routing to the native
                                              -- ask survives restart with several in-flight asks on one run
  tool_call_id          TEXT,                 -- the provider's id of the tool call the ask holds, from
                                              -- approval.requested.toolCallId; NULL where the provider sent none
                                              -- and on a card the daemon raised itself
  input_digest          TEXT,                 -- lower-case hex SHA-256 of the asked call's tool name and input as
                                              -- RFC 8785 canonical JSON, from approval.requested.inputDigest, by which
                                              -- a call made again under a new tool call id after a restart finds this
                                              -- card; NULL where the input has no canonical form or the card holds no call
  state                 TEXT NOT NULL DEFAULT 'pending'
                        CHECK(state IN ('pending', 'approved', 'rejected', 'canceled')),
                                              -- No 'expired' state and no deadline column: a request waits until it is
                                              -- answered. Moving the session's permission level leaves an open
                                              -- request pending for the person; only the person's answer lands
                                              -- 'approved' or 'rejected', and only an interrupt or any other end of
                                              -- its run and the provider process ending land 'canceled'. Nothing on
                                              -- this table is left for a sweep to settle and silence is never read
                                              -- as either a grant or a denial (Spec-010 §Required Behavior)
  created_at            TEXT NOT NULL,
  updated_at            TEXT NOT NULL,        -- last state-transition instant (a cancel carries no resolution row)
  CHECK((run_id IS NOT NULL AND workflow_run_id IS NULL AND wait_id IS NULL AND node_id IS NULL)
     OR (run_id IS NULL AND workflow_run_id IS NOT NULL AND wait_id IS NOT NULL))
                                              -- exactly one holder
) STRICT;

CREATE INDEX idx_approval_requests_run ON approval_requests(run_id);
-- One pending card per workflow wait: a second raise for the wait (a restart's reattach, a replayed
-- turn) reads the open card back and raises none.
CREATE UNIQUE INDEX idx_approval_requests_open_wait ON approval_requests(session_id, wait_id)
  WHERE wait_id IS NOT NULL AND state = 'pending';
CREATE INDEX idx_approval_requests_session ON approval_requests(session_id, created_at, id);
CREATE INDEX idx_approval_requests_state ON approval_requests(state) WHERE state = 'pending';
CREATE UNIQUE INDEX idx_approval_requests_ask ON approval_requests(run_id, ask_id) WHERE ask_id IS NOT NULL;
-- UNIQUE (run_id, ask_id): one approval row per ask id. The daemon mints the id once for each
-- provider ask it takes; a provider ask delivered again while it is held is matched to the held
-- one in memory, and one resent with none held (after a restart) is matched to its pending row by
-- tool_call_id and action, or, where no pending row holds that tool_call_id, to the oldest pending
-- row of the same action and input_digest no held ask owns, so no second row is minted for it
-- (Spec-010 one ask↔one approval)

-- Owner: Plan-009
CREATE TABLE approval_resolutions (
  request_id               TEXT PRIMARY KEY REFERENCES approval_requests(id),
                                              -- PK = the durable wire id (approvalRequestId): enforces the 1:1 decision row
                                              -- and keeps every column event-derivable for a rebuild here or on a peer (I-009-9).
                                              -- The first answer from any device settles the request.
  device_id                TEXT NOT NULL,     -- the answering device, the one whose connection carried the answer; a card
                                              -- answered elsewhere reads it as `Answered on <device>` (Spec-027 §Required Behavior)
  client_resolution_id     TEXT NOT NULL,     -- minted by the answering client and echoed on the resolution event; the same
                                              -- id sent again is answered with this row, any other answer is refused
  decision                 TEXT NOT NULL
                           CHECK(decision IN ('approved', 'rejected')),
  effective_scope          TEXT NOT NULL,     -- granted scope; = request scope unless the answer narrowed it (Spec-010 §Required Behavior);
                                              -- never broader than requested (domain invariant; Phase-2 enforced)
  remembered_scope_kind    TEXT               -- 'session' | 'project' when the answer made a rule, written with the rule's own
                                              -- record once its provider kept it; NULL for a one-time answer and for a rule
                                              -- its provider did not keep (Spec-010 §Interfaces And Contracts)
                           CHECK(remembered_scope_kind IS NULL OR remembered_scope_kind IN ('session', 'project')),
  remembered_scope_pattern TEXT,              -- the derived subject of that rule, nullable
  asked_scope_kind         TEXT               -- 'session' | 'project' when the answer asked for a rule, written with the
                                              -- answer, so a resend under the same client resolution id records that rule
                                              -- and no other; rebuilt from approval.approved / approval.rejected's
                                              -- rememberedScope; NULL for a one-time answer
                           CHECK(asked_scope_kind IS NULL OR asked_scope_kind IN ('session', 'project')),
  asked_scope_pattern      TEXT,              -- the derived subject of the rule asked for, nullable
  edited_action            TEXT,              -- the command or path as the person corrected it on the card, which is what
                                              -- runs (approval.approved.editedAction); NULL for an answer that changed
                                              -- nothing and for every decline
  decline_reason           TEXT,              -- the words the person typed on a decline, which go back to the agent
                                              -- (approval.rejected.declineReason); NULL for a decline without words and
                                              -- for every approval
  resolved_at              TEXT NOT NULL,
  CHECK((remembered_scope_kind IS NULL) = (remembered_scope_pattern IS NULL)), -- a rule names its subject
  CHECK((asked_scope_kind IS NULL) = (asked_scope_pattern IS NULL)),           -- a rule asked for names its subject
  CHECK(edited_action IS NULL OR decision = 'approved'),
  CHECK(decline_reason IS NULL OR decision = 'rejected')
) STRICT;

-- Owner: Plan-009
CREATE TABLE approval_correction_uses (
  request_id   TEXT PRIMARY KEY,              -- the approved card whose corrected command or path its provider's next ask
                                              -- carried out, one row each, so the correction runs once, across a restart too.
                                              -- No REFERENCES: the requests are rebuilt from the log, and this row outlives
                                              -- a rebuild; a session purge deletes it
  session_id   TEXT NOT NULL,
  used_at      TEXT NOT NULL
) STRICT;

CREATE INDEX idx_approval_correction_uses_session ON approval_correction_uses(session_id);

-- Owner: Plan-009
CREATE TABLE approval_orphaned_answers (
  approval_request_id  TEXT PRIMARY KEY,      -- a card answered while no live call held it, one row each, written in
                                              -- the answer's own write; a card answered live has none. No REFERENCES:
                                              -- the requests are rebuilt from the log, and this row outlives a rebuild;
                                              -- a session purge deletes it
  session_id           TEXT NOT NULL,
  run_id               TEXT NOT NULL,
  recorded_at          TEXT NOT NULL,
  call_handed_at       TEXT,                  -- claimed before the orphaned answer goes to the call made again, so it
                                              -- goes once; NULL until then
  continue_handed_at   TEXT                   -- claimed before the run's continue composes the answer; NULL until then,
                                              -- and again once a continue that failed gives it back
) STRICT;

CREATE INDEX idx_approval_orphaned_answers_session ON approval_orphaned_answers(session_id);

-- Owner: Plan-009
CREATE TABLE reviewer_denials (
  denial_id        TEXT PRIMARY KEY,          -- the denialId its approval.reviewer.denied names
  session_id       TEXT NOT NULL,
  provider_denial  TEXT NOT NULL              -- JSON: the provider's own record of the block, whole, written in the
                                              -- block's approval.reviewer.denied write; `Allow once` hands it back from here
) STRICT;

CREATE INDEX idx_reviewer_denials_session ON reviewer_denials(session_id);

-- Owner: Plan-009
-- The plan record, rebuilt from plan.proposed, plan.accepted, plan.handedOff, plan.kept and
-- plan.hold.ended. The plan's artifact is never changed; its state word is read here.
CREATE TABLE plans (
  id                TEXT PRIMARY KEY,  -- PlanId
  session_id        TEXT NOT NULL,     -- the planning session
  run_id            TEXT NOT NULL,
  artifact_id       TEXT NOT NULL REFERENCES artifact_manifests(id),
  title             TEXT NOT NULL,     -- the plan's first heading
  holds_request     INTEGER NOT NULL CHECK(holds_request IN (0, 1)), -- a held provider request waits on the verdict
  state             TEXT NOT NULL DEFAULT 'waiting'
                    CHECK(state IN ('waiting', 'accepted', 'handedOff', 'open')),
  fresh_session_id  TEXT,              -- set exactly when state = 'handedOff'
  resolved_by       TEXT,              -- the device whose verdict landed; NULL while pending and after plan.hold.ended
  resolved_at       TEXT,
  created_at        TEXT NOT NULL,
  CHECK((state = 'handedOff') = (fresh_session_id IS NOT NULL))
) STRICT;

CREATE INDEX idx_plans_session ON plans(session_id);
CREATE INDEX idx_plans_fresh_session ON plans(fresh_session_id) WHERE fresh_session_id IS NOT NULL;
-- A run's end reads the plans it still holds.
CREATE INDEX idx_plans_waiting_run ON plans(run_id) WHERE state = 'waiting';

-- Owner: Plan-010
-- The question record, rebuilt from question.asked, question.opened, question.canceled, the
-- user.message.sent that answers it and the admission of a queued answer. Its pages stay in its
-- question.asked event, read from there when an answer is checked; a secret answer is stored
-- nowhere.
CREATE TABLE questions (
  id                TEXT PRIMARY KEY,  -- QuestionId
  session_id        TEXT NOT NULL,
  run_id            TEXT,              -- the run that holds it, or
  wait_id           TEXT,              -- the workflow wait that holds it
  provider_request_id TEXT,            -- the provider's request a run's question came on, from question.asked.providerRequestId,
                                       -- so a request sent again after a restart finds its open record; NULL on a wait's question
  input_digest      TEXT,              -- the SHA-256 of question.asked.questions as RFC 8785 JSON, so the same pages asked
                                       -- again under a new request find their record; NULL on a wait's question
  is_agent_waiting  INTEGER NOT NULL CHECK(is_agent_waiting IN (0, 1)), -- 0: a queued message answers it
  state             TEXT NOT NULL DEFAULT 'open' CHECK(state IN ('waitingForRun', 'open', 'answered', 'canceled')),
  CHECK((run_id IS NULL) <> (wait_id IS NULL))
) STRICT;

CREATE INDEX idx_questions_session ON questions(session_id);
-- A run's end reads the questions it still holds, open or waiting for it.
CREATE INDEX idx_questions_unsettled_run ON questions(run_id) WHERE state IN ('waitingForRun', 'open');

-- Owner: Plan-010
-- Each queued message answering a question its agent does not wait for: inserted by the
-- user.message.sent naming it, deleted when the item is canceled or superseded; the item's
-- agent.queueItem.admitted answers the question and deletes every pairing of it, so of two
-- devices answering at once the first admitted wins.
CREATE TABLE question_answer_items (
  queue_item_id  TEXT PRIMARY KEY,
  question_id    TEXT NOT NULL REFERENCES questions(id)
) STRICT;

CREATE INDEX idx_question_answer_items_question ON question_answer_items(question_id);

-- Owner: Plan-010
-- Each answer given, or tool server's form closed, while no provider request held its question,
-- as after a restart before the provider asked again, written in the reply's own write; a question
-- replied to while a request held it has none. The question asked again and the run's continue
-- each claim their mark before the reply goes out, so neither hand repeats; the continue reads a
-- close as one line, `Declined` or `Canceled`. An answer holding a secret has no row: it is kept
-- in the daemon's memory only and lost at its next stop.
CREATE TABLE question_orphaned_answers (
  question_id         TEXT PRIMARY KEY,  -- no REFERENCES: the questions are rebuilt from the log, and this row
                                         -- outlives a rebuild; a session purge deletes it
  session_id          TEXT NOT NULL,
  run_id              TEXT NOT NULL,
  answer              TEXT,              -- JSON: the answers as question.resolve took them, or
  close               TEXT CHECK(close IN ('declined', 'canceled')), -- how the form closed
  recorded_at         TEXT NOT NULL,
  call_handed_at      TEXT,              -- the question asked again took it
  continue_handed_at  TEXT,              -- the run's continue took it
  CHECK((answer IS NULL) <> (close IS NULL))
) STRICT;

CREATE INDEX idx_question_orphaned_answers_session ON question_orphaned_answers(session_id);
```

The daemon keeps no table of approval rules: the providers keep them ([Spec-010 §Default Behavior](../../specs/010-approvals-permissions-and-trust-boundaries.md#default-behavior)), and a session's own answers are its `approval_resolutions` rows and its `approval.rule.remembered` and `approval.rule.revoked` events, which the inspector's `Rules` reads beside the providers' own rules.

---

## Credential Policy Reference (Plan-009)

A run's `executionPosture.credentialPolicyRef` is a plain reference naming the credential deny list the daemon handed the provider for that run ([Spec-010 §Required Behavior](../../specs/010-approvals-permissions-and-trust-boundaries.md#required-behavior) posture semantics). It rides the `agent.run.running` posture in `session_events` and needs no table of its own: deleting a session deletes it with the session's rows.

---

## Skill Record Table (Plan-026)

The console's own record for each skill folder. A skill is its folder, and every field the screen shows besides two lives in that folder: the record holds where the skill is available and its icon, and nothing else of the skill's own. Beside those it keeps the id the folder's address uses (`skillId`, `#/skills/<id>`), kept through a rename made in the app so two folders sharing a name never share an address, and the folder's path, which on an orphaned record is the last path the folder was known at. A folder renamed or deleted outside the app leaves its record orphaned, drawn in the `Folder gone` group with its icon and availability until it is reattached to a folder or discarded; nothing is rewritten or dropped silently. It is the skill half of the record mechanism `agent_definitions` is the agent half of, read through the same file watch.

It is **configuration, not session history**: not events-canonical, not rebuilt from the event log.

```sql
-- Owner: Plan-026
CREATE TABLE skill_records (
  id                TEXT NOT NULL PRIMARY KEY,  -- daemon-minted skillId, the folder's address; stable across a rename made in the app
  origin            TEXT NOT NULL  -- which place the folder lives in
                    CHECK(origin IN ('ours', 'claude', 'codex', 'plugin')),
  plugin_name       TEXT NOT NULL DEFAULT '',  -- the installing plugin's name on a plugin's skill, which is read-only; '' on every other origin
  scope             TEXT NOT NULL DEFAULT 'global'  -- global, or one project's own
                    CHECK(scope IN ('global', 'project')),
  scope_ref         TEXT NOT NULL DEFAULT '',  -- the project record's id at 'project'; '' at 'global'
  folder_path       TEXT NOT NULL,  -- the skill's folder; on an orphaned record, the last path the folder was known at
  availability      TEXT NOT NULL  -- JSON object, one boolean per provider the app runs ({ "claude": true, "codex": false }); a skill may be off everywhere. Seeded from the origin's default when the record is made
                    CHECK(json_valid(availability) AND json_type(availability) = 'object'),
  icon              TEXT,  -- NULL = the generic skill glyph; a glyph key from the console's own icon set
  orphaned          INTEGER NOT NULL DEFAULT 0  -- 1 while the folder is renamed or deleted outside the app and the record is neither reattached nor discarded
                    CHECK(orphaned IN (0, 1)),
  created_at        TEXT NOT NULL,
  updated_at        TEXT NOT NULL,
  CHECK((origin = 'plugin') = (plugin_name <> '')),
  CHECK((scope = 'global') = (scope_ref = ''))
) STRICT;

-- One live record per folder; an orphaned record keeps its last path without holding the folder.
CREATE UNIQUE INDEX idx_skill_records_folder ON skill_records(folder_path) WHERE orphaned = 0;
```

## Attention Tables (Plan-016)

The attention tables and the record of each provider's builds are in [Attention Tables (Plan-016)](local-sqlite-attention-tables.md).
