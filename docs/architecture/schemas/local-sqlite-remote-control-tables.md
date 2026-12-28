# Remote Control Tables (Plan-025)

The Remote Control tables of the daemon's one SQLite schema: this machine's own record and its verified view of the account's devices. The [Local SQLite Schema](local-sqlite-schema.md) holds its pragmas, its conventions and every other area.

## This Machine

```sql
-- Owner: Plan-025
-- This machine: its id and its owner's user id, both minted at the daemon's first start and kept
-- the same at every later start; the friendly name read then (Spec-002), which a rename replaces;
-- and the public halves pinning its identity key and channel key. One row.
CREATE TABLE local_machine (
  singleton            INTEGER PRIMARY KEY CHECK (singleton = 1),
  machine_id           TEXT NOT NULL,
  owner_user_id        TEXT NOT NULL,  -- a hosted account signed in to later attaches to it
  name                 TEXT NOT NULL,
  minted_at            TEXT NOT NULL,
  identity_public_key  BLOB,           -- NULL until the first mint, replaced at relink or sign-in
  channel_public_key   BLOB            -- NULL until the first mint, replaced at relink or sign-in
) STRICT;

-- Owner: Plan-015
-- The credential store keeps dpop-key, refresh-token and each owed-revoke-<uuid>.
-- The first verified sign-in sets this origin permanently. Its host is the passkey rpId.
-- Sign-out clears both user fields and preserves any refusal cause until sign-in.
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

-- Owner: Plan-025
-- The sign-in transaction records this machine under its local owner. The row survives
-- sign-out and identifies the owner for workflow starts. It never gates a key replacement.
CREATE TABLE machine_trust_state (
  machine_id        TEXT NOT NULL,
  owner_user_id     TEXT NOT NULL,
  established_at    TEXT NOT NULL,  -- first registration; a re-registration keeps it
  updated_at        TEXT NOT NULL,
  PRIMARY KEY (machine_id, owner_user_id)
) STRICT;
```

## The Account's Devices

Each machine keeps its own verified view of the account's devices, which the channel's handshake reads, and the ports it shares with them ([Spec-027](../../specs/027-remote-control.md)). Settings › Devices lists both. The account's trust is an append-only chain of signed statements, each naming the hash of the one before it. Every machine verifies the chain itself and trusts a key only when a path of `machine.added`, `device.linked` and `account.passkey.added` statements reaches it from its own machine key, each signed while its signer was still trusted at that point in the chain. A `device.revoked`, `machine.removed` or `account.passkey.removed` ends the key it names at that point: a statement that key signs afterward is refused, and what it signed before stands, so every device, machine and passkey it added stays trusted. An ended key is never trusted again.

```sql
-- Owner: Plan-025
-- The verified chain, append-only. Kept until the account is gone; a forgotten device's
-- `device.revoked` stays in it.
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

-- Owner: Plan-025
-- The current copy of the device's notification settings and push keys, supplied through
-- its own authenticated channel. Revocation removes the copy and all its push receipts.
CREATE TABLE device_notification_settings (
  relay_origin          TEXT NOT NULL,
  user_id               TEXT NOT NULL,
  device_id             TEXT NOT NULL,
  trusted_by_statement  TEXT NOT NULL,
  settings              TEXT NOT NULL,    -- DeviceNotificationSettingsUpdateRequest JSON
  after_version         INTEGER NOT NULL, -- machine-wide attention version at handoff
  web_after_moment      TEXT,             -- exclusive cursor for this link's next visible Web Push
  PRIMARY KEY (relay_origin, user_id, device_id),
  FOREIGN KEY (relay_origin, user_id, trusted_by_statement)
    REFERENCES trust_statements(relay_origin, user_id, statement_hash) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- Owner: Plan-025
-- The ports this machine shares with the account's devices: only listed ports, and only loopback,
-- forwarded through the channel. A row stays until the port is removed from the list.
CREATE TABLE shared_ports (
  port      INTEGER PRIMARY KEY
            CHECK(port BETWEEN 1 AND 65535),
  -- First unambiguous location on Windows, kept until unshare. NULL before resolution
  -- and on single-place hosts. A listening process may change within the same place.
  place     TEXT CHECK(place IS NULL OR json_valid(place)),
  added_at  TEXT NOT NULL
) STRICT;
```
