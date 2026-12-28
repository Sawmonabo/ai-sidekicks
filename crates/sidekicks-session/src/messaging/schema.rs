//! The messaging part of the daemon's schema: the exchanges between pairs of sessions, the
//! paused messages, pending delivery notes, waits and reminders.
//! Each is daemon state its own writes keep, never a projection of the log, and no table holds a
//! hosted message's words, which stay in the session's own events. No table refers to `sessions`:
//! the purge deletes a session's rows before its directory row.

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_store::database::schema::{SESSION_EVENTS_TABLE, SchemaPart, SchemaParts};
use sidekicks_store::database::sql_list::sql_list_of_every;

use sidekicks_provider::driver::agent_tools::AgentToolWait;

/// The store's own list, which holds the session directory every write here is checked against,
/// and the messaging part.
pub fn schema_parts() -> SchemaParts {
    sidekicks_store::database::schema::schema_parts()
        .with_part(SchemaPart::new("session_messaging", messaging_schema_sql()))
}

fn messaging_schema_sql() -> String {
    let results = SessionEventType::WorkflowResultsPosted.as_str();
    let wait_forms = sql_list_of_every::<AgentToolWait>();
    format!(
        "
-- ---------------------------------------------------------------------------
-- Sessions talking to each other.
-- ---------------------------------------------------------------------------
-- One row per pair of sessions trading messages, the two ids in ascending order so A to B and B
-- to A are one row and one count. The row is made at the pair's first message and deleted when
-- the person writes in either session, so a row always counts at least one message.
CREATE TABLE session_exchanges (
  session_id                 TEXT NOT NULL,   -- the lower of the pair's two ids
  peer_session_id            TEXT NOT NULL,   -- the higher; each session's line reads the other
  -- The messages the two traded since the person last wrote in either: a fact each session's row
  -- shows, never a limit.
  messages_since_user_wrote  INTEGER NOT NULL CHECK (messages_since_user_wrote >= 1),
  latest_event_id            TEXT NOT NULL UNIQUE,  -- sending event of the last counted message
  started_at                 TEXT NOT NULL,
  updated_at                 TEXT NOT NULL,   -- the latest message, which picks a session's line
  PRIMARY KEY (session_id, peer_session_id),
  -- An interrupt on either session reads this row to reach the other, so the pair is stored and
  -- the direction of the last message is not.
  CHECK (session_id < peer_session_id)
) STRICT;

CREATE INDEX idx_session_exchanges_peer ON session_exchanges(peer_session_id);

-- Incoming webhooks never share credentials or receivers with workflow triggers.
-- Replacing a subscription always issues a new id. Only its verifier survives creation.
CREATE TABLE session_webhooks (
  id                 TEXT PRIMARY KEY,
  session_id         TEXT NOT NULL,
  token_hash         TEXT NOT NULL,
  source             TEXT NOT NULL,
  events             TEXT NOT NULL CHECK(json_valid(events)),
  target             TEXT NOT NULL CHECK(json_valid(target))
) STRICT;

CREATE INDEX idx_session_webhooks_session ON session_webhooks(session_id);

-- One immutable receipt per accepted key. The original event owns the only body.
CREATE TABLE session_webhook_receipts (
  subscription_id    TEXT NOT NULL REFERENCES session_webhooks(id) ON DELETE CASCADE,
  key_hash           TEXT NOT NULL,
  payload_hash       TEXT NOT NULL,
  message_id         TEXT NOT NULL UNIQUE,
  PRIMARY KEY(subscription_id, key_hash)
) STRICT;

-- Every message addressed to a paused session, in arrival order, delivered one at a time in that
-- order when it continues; each row is deleted in the write that records its delivery, so the
-- table is empty whenever nothing is held.
CREATE TABLE session_paused_message_queue (
  target_session_id  TEXT NOT NULL,     -- the paused session the message is addressed to
  -- Arrival order at the daemon, per target: a counter, never a time, so two arrivals in one
  -- millisecond keep their order.
  arrival_sequence   INTEGER NOT NULL CHECK (arrival_sequence >= 1),
  source_session_id  TEXT NOT NULL,     -- the original sender address
  -- The original event holds the words, on the recipient for external sources.
  source_event_id    TEXT NOT NULL,
  arrived_at         TEXT NOT NULL,
  attempts           INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 2),
  attempt_target     TEXT CHECK (attempt_target IS NULL OR
                                 (attempts > 0 AND json_valid(attempt_target))),
  PRIMARY KEY (target_session_id, arrival_sequence),
  -- One hold per send, so a delivery tried again after a restart holds nothing twice.
  UNIQUE (target_session_id, source_event_id)
) STRICT;

CREATE INDEX idx_paused_messages_source ON session_paused_message_queue(source_session_id);

-- One id on both computers. Hosted messages retain their original session event.
-- A terminal stores delivery state and a turn key without saving prompt or answer text.
CREATE TABLE session_peer_deliveries (
  sequence       INTEGER PRIMARY KEY,
  message_id     TEXT NOT NULL UNIQUE,
  session_id     TEXT NOT NULL,
  -- Keep creation proof even when first delivery fails. On admission the
  -- original request digest moves into the immutable delivery binding.
  start_digest   TEXT,
  creation_result TEXT,
  binding        TEXT CHECK ((binding IS NOT NULL AND json_valid(binding)
                     AND start_digest IS NULL) OR
                   (binding IS NULL AND start_digest IS NOT NULL AND attempted = 1 AND finished = 1
                     AND terminal_state IS NULL AND terminal_turn IS NULL)),
  terminal_state TEXT,
  terminal_turn  TEXT,
  attempted      INTEGER NOT NULL DEFAULT 0 CHECK (attempted IN (0, 1)),
  finished       INTEGER NOT NULL DEFAULT 0 CHECK (finished IN (0, 1))
) STRICT;
CREATE INDEX idx_peer_deliveries_open ON session_peer_deliveries(sequence) WHERE finished = 0;
CREATE INDEX idx_peer_deliveries_session ON session_peer_deliveries(session_id);

-- A private outbox selection precedes the first payload byte. Its complete
-- file facts commit with the route. Cleanup evidence survives receipt purge.
CREATE TABLE session_peer_snapshots (
  sequence    INTEGER PRIMARY KEY,
  file_key    TEXT NOT NULL UNIQUE,
  message_id  TEXT NOT NULL,
  owner       TEXT NOT NULL,
  folder      TEXT NOT NULL CHECK (json_valid(folder)),
  entry       TEXT NOT NULL CHECK (json_valid(entry)),
  published   TEXT CHECK (published IS NULL OR json_valid(published)),
  retiring    INTEGER NOT NULL DEFAULT 0 CHECK (retiring IN (0,1))
) STRICT;

-- A native tool call or addressed draft keeps its original request digest.
-- An unfinished start already owns its creation key. The original checkout
-- is needed only until the first prompt commits.
CREATE TABLE session_local_receipts (
  message_id         TEXT COLLATE NOCASE PRIMARY KEY,
  source_session_id  TEXT NOT NULL,
  target_session_id  TEXT,
  request_digest     TEXT NOT NULL,
  creation_key       TEXT UNIQUE,
  creation_result    TEXT,
  checkout           TEXT CHECK (checkout IS NULL OR json_valid(checkout)),
  -- A question keeps the copy id and caller, never the question or answer.
  question           TEXT CHECK (question IS NULL OR json_valid(question)),
  admitted           INTEGER NOT NULL CHECK (admitted IN (0, 1)),
  CHECK (admitted = 0 OR target_session_id IS NOT NULL)
) STRICT;
CREATE INDEX idx_local_receipts_source ON session_local_receipts(source_session_id);
CREATE INDEX idx_pending_questions ON session_local_receipts(message_id)
  WHERE question IS NOT NULL AND admitted=0
    AND json_extract(question,'$.child')=0 AND json_extract(question,'$.terminal') IS NULL;

-- Two external terminals have no local event. A completed delivery retains only
-- the parties, the first receipt time and the disposition, never its contents.
CREATE TABLE session_terminal_receipts (
  message_id         TEXT PRIMARY KEY,
  source_session_id  TEXT NOT NULL,
  target_session_id  TEXT NOT NULL,
  created_at         TEXT NOT NULL,
  terminal_state     TEXT NOT NULL CHECK (json_valid(terminal_state))
) STRICT;
CREATE INDEX idx_terminal_receipts_source ON session_terminal_receipts(source_session_id);
CREATE INDEX idx_terminal_receipts_target ON session_terminal_receipts(target_session_id);

-- For hosted sends the event ids point at the original and latest log events.
-- Without a log, both ids name the private receipt. Only the open row holds its
-- route and turn for recovery. It holds no message text or files.
CREATE TABLE session_open_sends (
  message_id         TEXT PRIMARY KEY,
  source_session_id  TEXT NOT NULL,
  target_session_id  TEXT NOT NULL,
  source_event_id    TEXT NOT NULL,
  latest_event_id    TEXT NOT NULL,
  terminal_route     TEXT CHECK (terminal_route IS NULL OR json_valid(terminal_route)),
  terminal_provider  TEXT,
  terminal_conversation TEXT CHECK ((terminal_provider IS NULL) = (terminal_conversation IS NULL)),
  attempts           INTEGER NOT NULL DEFAULT 1 CHECK (attempts BETWEEN 1 AND 2),
  attempt_target     TEXT CHECK (attempt_target IS NULL OR json_valid(attempt_target))
) STRICT;

CREATE INDEX idx_open_sends_source ON session_open_sends(source_session_id);
CREATE INDEX idx_open_sends_target ON session_open_sends(target_session_id);

-- What each session waits on: one row per awaited session of one waiting call, so the call is
-- answered or woken at the first of them to finish or need the person, and still is after a
-- restart.
CREATE TABLE session_waits (
  session_id          TEXT NOT NULL,   -- the waiting session
  tool_call_id        TEXT NOT NULL,   -- the provider's id of the call that waits
  awaited_session_id  TEXT NOT NULL,
  target              TEXT NOT NULL,   -- name, provider, origin and the turn the waiter follows
  message_id          TEXT UNIQUE,     -- an explicit wait after a send or start
  received            INTEGER NOT NULL DEFAULT 0 CHECK (received IN (0, 1)),
  turn_record         TEXT,            -- the exact turn the provider took the message into
  -- How the caller's provider waits: the call held open, or answered at once and the session
  -- woken later.
  form                TEXT NOT NULL CHECK (form IN ({wait_forms})),
  created_at          TEXT NOT NULL,
  caller_run          TEXT AS (COALESCE(json_extract(target, '$.caller_run'), '')) VIRTUAL,
  UNIQUE (session_id, caller_run, tool_call_id, awaited_session_id)
) STRICT;

-- The calls waiting on a session, which its finish or its need of the person wakes.
CREATE INDEX idx_session_waits_awaited ON session_waits(awaited_session_id);

-- A reminder's durable row owns the complete note until delivery or session deletion.
CREATE TABLE session_reminders (
  id          TEXT PRIMARY KEY CHECK (length(CAST(id AS BLOB)) <= 36),
  session_id  TEXT NOT NULL,
  note        TEXT NOT NULL,
  set_at      TEXT NOT NULL,
  due_at      TEXT NOT NULL CHECK (length(CAST(due_at AS BLOB)) <= 24)
) STRICT;

-- The timer checks ownership without loading notes. The stored instant and the two
-- UUIDs take 96 bytes. The reminder ID orders simultaneous notes across page boundaries.
CREATE INDEX idx_session_reminders_due ON session_reminders(due_at, id, session_id);
CREATE INDEX idx_session_reminders_session ON session_reminders(session_id);

-- A tool outcome or a link to a posted result. Its summary and files stay in the event.
CREATE TABLE session_delivery_notes (
  sequence           INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id         TEXT NOT NULL,
  note               TEXT,
  submission         TEXT CHECK (submission IS NULL OR json_valid(submission)),
  workflow_event_id  TEXT UNIQUE REFERENCES {SESSION_EVENTS_TABLE}(id) ON DELETE CASCADE,
  CHECK ((note IS NULL) <> (workflow_event_id IS NULL))
) STRICT;

CREATE INDEX idx_session_delivery_notes ON session_delivery_notes(session_id, sequence);

-- Only a new original post queues a delivery. Repair preserves pending notes separately.
CREATE TRIGGER trg_workflow_result_delivery AFTER INSERT ON {SESSION_EVENTS_TABLE}
WHEN NEW.type = '{results}' AND NEW.causation_id IS NULL AND NEW.historical = 0
BEGIN
  INSERT INTO session_delivery_notes (session_id, workflow_event_id)
  VALUES (NEW.session_id, NEW.id);
END;
"
    )
}
