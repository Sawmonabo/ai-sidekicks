-- A page and its digest remain immutable through recovery. Each receipt bit represents
-- one position in that page and is replaced from the actual bytes on reconnect.
CREATE TABLE session_transfer_blocks (
  transfer_id TEXT NOT NULL REFERENCES session_transfers(id) ON DELETE CASCADE,
  number      INTEGER NOT NULL CHECK(number >= 0),
  digest      TEXT NOT NULL,
  inventory   TEXT NOT NULL CHECK(json_valid(inventory)),
  verified    INTEGER NOT NULL DEFAULT 0 CHECK(verified >= 0),
  verified_bytes INTEGER NOT NULL DEFAULT 0 CHECK(verified_bytes >= 0),
  -- Page zero proves that the full inventory was accepted. Keep the account selected
  -- immediately before native installation even if the staging directory is lost.
  activation_account TEXT CHECK(activation_account IS NULL OR number=0),
  PRIMARY KEY (transfer_id, number)
) STRICT, WITHOUT ROWID;
