-- A page and its digest remain immutable through recovery. Each receipt bit represents
-- one position in that page and is replaced from the actual bytes on reconnect.
CREATE TABLE session_transfer_blocks (
  transfer_id TEXT NOT NULL REFERENCES session_transfers(id) ON DELETE CASCADE,
  number      INTEGER NOT NULL CHECK(number >= 0),
  digest      TEXT NOT NULL,
  inventory   TEXT NOT NULL CHECK(json_valid(inventory)),
  verified    INTEGER NOT NULL DEFAULT 0 CHECK(verified >= 0),
  verified_bytes INTEGER NOT NULL DEFAULT 0 CHECK(verified_bytes >= 0),
  -- Only the receiver checkpoints local preparation. An installation can resume
  -- from these exact receipts even after loss of its whole staging generation.
  workspace_receipt TEXT CHECK(workspace_receipt IS NULL OR
      (number=0 AND json_valid(workspace_receipt))),
  -- Rollback must remain possible after the sender has retired its copy.
  -- Retain only the verified inventory and Git listing, never the file bodies.
  workspace_inventory BLOB CHECK(workspace_inventory IS NULL OR workspace_receipt IS NOT NULL),
  workspace_index BLOB CHECK(workspace_index IS NULL OR workspace_inventory IS NOT NULL),
  activation_receipt TEXT CHECK(activation_receipt IS NULL OR
      (workspace_receipt IS NOT NULL AND json_valid(activation_receipt))),
  PRIMARY KEY (transfer_id, number)
) STRICT, WITHOUT ROWID;
