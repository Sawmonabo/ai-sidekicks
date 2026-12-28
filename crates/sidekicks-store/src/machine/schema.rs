//! This machine's part of the daemon's schema: its own record, minted at the daemon's first start,
//! with the public halves of its two keys, set at first mint and replaced together, and
//! its registration, and its hosted sign-in.

/// This machine's tables.
pub(crate) const MACHINE_SCHEMA_SQL: &str = "
-- ---------------------------------------------------------------------------
-- This machine: its id and its owner's user id, both minted at the daemon's
-- first start, its friendly name, read then and replaced when the machine is
-- renamed, and the pins of its two keys. One row.
-- ---------------------------------------------------------------------------
CREATE TABLE local_machine (
  singleton            INTEGER PRIMARY KEY CHECK (singleton = 1),
  machine_id           TEXT NOT NULL,
  -- A hosted account signed in to later attaches to it.
  owner_user_id        TEXT NOT NULL,
  name                 TEXT NOT NULL,
  minted_at            TEXT NOT NULL,           -- RFC 3339 UTC, ms precision
  -- The 32-byte public halves of the Ed25519 identity key and the X25519
  -- channel key the credential store holds: NULL until the first mint sets
  -- both. Only a relink or a sign-in after key loss or change mints both again.
  -- The account trusts a replacement once the person's passkey signs it.
  identity_public_key  BLOB,
  channel_public_key   BLOB
) STRICT;

-- This machine's hosted sign-in, beside the secrets the credential store
-- keeps: the relay's origin, which is also the passkey check's relying party,
-- the account it is signed in as (NULL while signed out), and why the relay
-- signed it out, cleared at the next sign-in. One row.
CREATE TABLE hosted_account (
  singleton         INTEGER PRIMARY KEY CHECK (singleton = 1),
  relay_origin      TEXT NOT NULL,              -- set at the first successful sign-in
  relay_spki        TEXT,                       -- NULL for platform trust, else SHA-256 hex
  user_id           TEXT,
  display_name      TEXT,
  signed_out_cause  TEXT CHECK (
    signed_out_cause IN ('reusedSignIn', 'machineRemoved', 'unusedSignIn', 'machineKeyChanged')
  ),
  -- Keep just the removed user until the settings file forgets this machine's approval.
  remote_cleanup_user TEXT CHECK (remote_cleanup_user IS NULL OR user_id IS NULL),
  CHECK ((user_id IS NULL) = (display_name IS NULL)),
  CHECK (user_id IS NULL OR signed_out_cause IS NULL)
) STRICT;

-- A sign-out retains the verified prefix for this issuer and hosted account.
-- A later sign-in can only extend the chain, never replace its opening or fork it.
CREATE TABLE trust_statements (
  position          INTEGER PRIMARY KEY,
  relay_origin      TEXT NOT NULL,
  user_id           TEXT NOT NULL,
  statement_hash    TEXT NOT NULL,
  previous_hash     TEXT,
  kind              TEXT NOT NULL CHECK (kind IN (
    'device.linked', 'device.renamed', 'device.revoked', 'account.passkey.added',
    'account.passkey.removed', 'machine.added', 'machine.renamed', 'machine.removed'
  )),
  statement         BLOB NOT NULL,
  UNIQUE (relay_origin, user_id, statement_hash),
  UNIQUE (relay_origin, user_id, previous_hash)
) STRICT;

CREATE UNIQUE INDEX idx_trust_statements_opening
  ON trust_statements(relay_origin, user_id) WHERE previous_hash IS NULL;
CREATE INDEX idx_trust_statements_order
  ON trust_statements(relay_origin, user_id, position);

-- The last notification handoff, bound to the link that authorized it.
CREATE TABLE device_notification_settings (
  relay_origin          TEXT NOT NULL,
  user_id               TEXT NOT NULL,
  device_id             TEXT NOT NULL,
  trusted_by_statement  TEXT NOT NULL,
  settings              TEXT NOT NULL,
  after_version         INTEGER NOT NULL,
  web_after_moment      TEXT,
  PRIMARY KEY (relay_origin, user_id, device_id),
  FOREIGN KEY (relay_origin, user_id, trusted_by_statement)
    REFERENCES trust_statements(relay_origin, user_id, statement_hash) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- This machine's registration: one row per machine and owning user.
CREATE TABLE machine_trust_state (
  machine_id      TEXT NOT NULL,
  owner_user_id   TEXT NOT NULL,
  established_at  TEXT NOT NULL,                -- first registration; a re-registration keeps it
  updated_at      TEXT NOT NULL,
  PRIMARY KEY (machine_id, owner_user_id)
) STRICT;
";
