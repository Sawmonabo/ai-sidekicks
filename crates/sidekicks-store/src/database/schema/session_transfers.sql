-- The destination keeps its own inert reservation. An activation receipt and the
-- session publication commit together. Neither endpoint deletes settled receipts.
CREATE TABLE session_transfers (
  accepted                INTEGER PRIMARY KEY,
  id                      TEXT NOT NULL UNIQUE,
  session_id              TEXT NOT NULL,
  destination_session_id  TEXT NOT NULL,
  machine_id              TEXT NOT NULL,
  incoming                INTEGER NOT NULL CHECK(incoming IN (0, 1)),
  revision                INTEGER NOT NULL CHECK(revision >= 1),
  mode                    TEXT NOT NULL CHECK(mode IN ({modes})),
  phase                   TEXT NOT NULL CHECK(phase IN ({phases})),
  pin                     TEXT NOT NULL,
  request_digest          TEXT NOT NULL,
  inventory_digest        TEXT,
  plan                    TEXT NOT NULL CHECK(json_valid(plan)),
  verified                INTEGER NOT NULL DEFAULT 0 CHECK(verified BETWEEN 0 AND total),
  total                   INTEGER NOT NULL DEFAULT 0 CHECK(total >= 0),
  retry                   INTEGER NOT NULL DEFAULT 0 CHECK(retry IN (0, 1)),
  reason                  TEXT,
  storage                 TEXT CHECK(storage IS NULL OR json_valid(storage)),
  -- Existing run whose shared parent was proved absent before sibling allocation.
  lost_generation         TEXT,
  discard_pending         INTEGER NOT NULL DEFAULT 0 CHECK(discard_pending IN (0, 1)),
  CHECK((session_id = destination_session_id) = (mode = 'move'))
) STRICT;

CREATE INDEX idx_transfer_source ON session_transfers(session_id, incoming);
CREATE INDEX idx_transfer_destination ON session_transfers(destination_session_id, incoming);
CREATE UNIQUE INDEX idx_transfer_open_source ON session_transfers(session_id)
  WHERE incoming = 0 AND phase NOT IN ('complete','canceled','failed');
CREATE UNIQUE INDEX idx_transfer_open_destination ON session_transfers(destination_session_id)
  WHERE incoming = 1 AND phase NOT IN ('complete','canceled','failed');

-- A null machine is the local installation. A forwarding row survives the
-- retirement of the local session and every subsequent move back here.
CREATE TABLE session_owners (
  session_id  TEXT PRIMARY KEY,
  machine_id  TEXT,
  revision    INTEGER NOT NULL CHECK(revision >= 1),
  transfer_id TEXT NOT NULL REFERENCES session_transfers(id)
) STRICT;

-- Every admission path and every transaction that can mutate the session
-- checks the same durable freeze. Once captured, a copy releases the source.
CREATE VIEW session_frozen(session_id) AS
  SELECT session_id FROM session_owners WHERE machine_id IS NOT NULL
  UNION ALL
  SELECT session_id FROM session_transfers WHERE incoming = 0 AND
    (phase = 'preparing' OR (mode = 'move' AND phase IN ('sending','checking','opening')));

-- A returning owner's retained prefix is immutable. Remember the native conversation
-- under which each carried run was imported without rewriting its opening event.
CREATE TABLE session_transfer_runs (
  session_id TEXT NOT NULL REFERENCES session_create_requests(session_id) ON DELETE CASCADE,
  origin     TEXT NOT NULL,
  run_id     TEXT NOT NULL,
  PRIMARY KEY(session_id,origin,run_id)
) STRICT;
