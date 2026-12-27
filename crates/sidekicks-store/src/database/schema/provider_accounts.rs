//! The provider accounts' part of the daemon's schema: the registry of the accounts this machine
//! may run against, truth no event rebuilds; the newest quota reading per account and limit, a
//! cache each read replaces; and one row per turn an account paid for, projected from the session
//! log's usage events. Provider logins live in credential homes and pasted credentials in the
//! keychain. No column holds credential material.

use sidekicks_contracts::provider::account::record::{
    BillingMode, ProviderAccountHealthState, ProviderAccountUsageWindowSource, ProviderAuthMode,
};

use crate::database::sql_list::sql_list_of_every;

/// The provider accounts' tables, indexes and triggers, in foreign-key order.
pub(super) fn provider_accounts_schema_sql() -> String {
    let billing_modes = sql_list_of_every::<BillingMode>();
    let health_states = sql_list_of_every::<ProviderAccountHealthState>();
    let indeterminate = <&'static str>::from(ProviderAccountHealthState::Indeterminate);
    let auth_modes = sql_list_of_every::<ProviderAuthMode>();
    let reading_sources = sql_list_of_every::<ProviderAccountUsageWindowSource>();
    format!(
        "
-- ---------------------------------------------------------------------------
-- Provider accounts and their quota readings.
-- ---------------------------------------------------------------------------
CREATE TABLE provider_accounts (
  -- Daemon-minted and immutable, never derived from credential material or a provider's subject.
  account_id                TEXT NOT NULL PRIMARY KEY,
  -- The open provider id, with no CHECK: the service checks it against the registered drivers
  -- where it comes in, and a stored row keeps it as written.
  provider                  TEXT NOT NULL,
  -- The name the person typed for an account added from a pasted token or API key, which its
  -- provider names nowhere; NULL on every other account. Personal data.
  display_label             TEXT,
  -- The full-Unicode case fold of display_label, written by the store on every insert and rename
  -- so the unique index compares names the way the screen does; NULL exactly where it is.
  display_label_folded      TEXT,
  -- The daemon builds each spawn environment from this path and never inherits ambient provider
  -- credentials.
  credential_home_path      TEXT NOT NULL,
  -- The original home and, when separate, the credential store directory. NULL grants no access.
  credential_home_identity  TEXT CHECK(credential_home_identity IS NULL
                                       OR json_valid(credential_home_identity)),
  -- Each distribution and its private folder selection, in order of first use.
  distribution_homes        TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(distribution_homes)),
  -- Starts at 1 and is bumped at every credential-home transition; below 1 a reading would sort
  -- before the account it describes.
  credential_generation     INTEGER NOT NULL DEFAULT 1 CHECK(credential_generation >= 1),
  -- A replacement blocks keychain reads until accepted, rolled back or confirmed deleted.
  token_replacement_pending INTEGER NOT NULL DEFAULT 0 CHECK(token_replacement_pending IN (0, 1)),
  -- How the account is charged; unknown is honest absence, never metered.
  billing_mode              TEXT NOT NULL CHECK(billing_mode IN ({billing_modes})),
  -- The provider's current account, the one a new run starts on; one per provider.
  is_default                INTEGER NOT NULL DEFAULT 0 CHECK(is_default IN (0, 1)),
  -- The stored outcome of the last validation, with the credential-home observation taken with
  -- it. NULL until first probed. A registry read never re-derives it, so a read spawns nothing.
  health_state              TEXT
                            CHECK(health_state IS NULL OR health_state IN ({health_states})),
  -- When health_state was observed; not updated_at, which a relabel moves.
  health_observed_at        TEXT,
  -- The state of the last reading that could tell, never indeterminate: what a probe's crossing
  -- into or out of being signed in is judged against, so a reading that could not tell between
  -- two that could never reads as a crossing. NULL until a reading told.
  known_health_state        TEXT
                            CHECK(known_health_state IS NULL
                              OR (known_health_state IN ({health_states})
                                  AND known_health_state != '{indeterminate}')),
  -- The mode the provider's own status surface reports, never assumed; unknown is a mode this
  -- daemon does not recognize.
  observed_auth_mode        TEXT
                            CHECK(observed_auth_mode IS NULL
                              OR observed_auth_mode IN ({auth_modes})),
  last_refresh_observed_at  TEXT,               -- NULL means not observed, never fine
  -- When the credential was issued: the observed sign-in, or a token's issuance time. Never the
  -- registration time. NULL renders the re-login estimate as unknown.
  logged_in_at              TEXT,
  -- An expected end supplied by the provider. A refresh never extends this login.
  sign_in_needed_at_estimate TEXT,
  -- Provider-reported identity, so two accounts of one provider can be told apart. Replaced by a
  -- later observation; never logged, evented or put on an error.
  observed_account_email    TEXT,
  observed_account_plan     TEXT,               -- the plan id exactly as the provider sends it
  observed_account_org_id   TEXT,
  observed_account_org_name TEXT,
  -- Removal marks this first, then destroys the stored token, then deletes the row: SQLite and the
  -- credential store commit separately, so a crash strands a row marked unusable, never a live
  -- secret. Admission refuses a marked account.
  removal_intent            INTEGER NOT NULL DEFAULT 0 CHECK(removal_intent IN (0, 1)),
  -- The limits read's place on its throttle ladder: 0 when the last read answered, one step up
  -- for each read the provider throttled or refused since. Kept here so a restart resumes it.
  read_hold_rung            INTEGER NOT NULL DEFAULT 0 CHECK(read_hold_rung >= 0),
  read_held_until           TEXT,               -- when the latest hold ends; NULL until one is set
  -- When the last complete limits read was taken, NULL for sparse readings. It names
  -- the account's whole set, so each stored window reads as read no earlier, and a read that
  -- changed no window writes only this, never an event.
  limits_read_at            TEXT,
  -- A paid check reserves its interval before dispatch. Only a confirmed reading
  -- replaces the attempt, so a crash or an uncertain reply cannot invite another turn.
  token_check_pending_at    TEXT,
  token_check_read_at       TEXT,
  -- An account's redeemable limit resets from its last limits read; NULL where the read
  -- carried none.
  reset_credits_available   INTEGER
                            CHECK(reset_credits_available IS NULL OR reset_credits_available >= 0),
  created_at                TEXT NOT NULL,
  updated_at                TEXT NOT NULL,
  -- The observation is a pair: a reading without its time, or a time without a reading, is
  -- refused.
  CHECK((health_state IS NULL) = (health_observed_at IS NULL)),
  -- A typed name and its fold are written together, so the unique index never misses a name.
  CHECK((display_label IS NULL) = (display_label_folded IS NULL))
) STRICT;

-- Shared by every account. Only the daemon sees the digests of completed source/destination pairs.
CREATE TABLE provider_memory_imports (
  provider TEXT PRIMARY KEY,
  completed TEXT NOT NULL CHECK(json_valid(completed)),
  outcome TEXT NOT NULL CHECK(json_valid(outcome))
) STRICT;

-- One current account per provider. Two concurrent updates would each see no other; the index
-- refuses the second.
CREATE UNIQUE INDEX provider_accounts_one_default_per_provider
  ON provider_accounts(provider)
  WHERE is_default = 1;

-- One account per credential home, across providers: two rows on one home would share
-- credentials and spend.
CREATE UNIQUE INDEX provider_accounts_unique_credential_home
  ON provider_accounts(credential_home_path);

-- One typed name per provider, compared by its fold, where a name is present.
CREATE UNIQUE INDEX provider_accounts_unique_display_label
  ON provider_accounts(provider, display_label_folded)
  WHERE display_label_folded IS NOT NULL;

-- A typed name is renamed only on an account that carries one: an account its provider names
-- never gains one, and a pasted-token account never loses its.
CREATE TRIGGER trg_provider_accounts_display_label_kept
  BEFORE UPDATE OF display_label ON provider_accounts
  WHEN (OLD.display_label IS NULL) != (NEW.display_label IS NULL)
BEGIN
  SELECT RAISE(ABORT, 'display_label is renamed only on an account that carries one');
END;

-- The table's rules against INSERT OR REPLACE, which deletes every row it collides with instead
-- of refusing, fires no UPDATE trigger and cascades the delete to the account's quota readings.
-- Refused before the insert: one that names an account already held, which is changed by UPDATE
-- so the rules above see it, and one that collides with another account on a unique index, which
-- REPLACE would answer by deleting that account. A plain INSERT meets the same refusal.
CREATE TRIGGER trg_provider_accounts_never_written_over
  BEFORE INSERT ON provider_accounts
  WHEN EXISTS (SELECT 1 FROM provider_accounts AS held WHERE held.account_id = NEW.account_id)
BEGIN
  SELECT RAISE(ABORT, 'an account is changed by UPDATE, never written over');
END;

CREATE TRIGGER trg_provider_accounts_display_label_unique_on_replace
  BEFORE INSERT ON provider_accounts
  WHEN NEW.display_label_folded IS NOT NULL AND EXISTS (
    SELECT 1 FROM provider_accounts AS held
    WHERE held.provider = NEW.provider
      AND held.display_label_folded = NEW.display_label_folded
      AND held.account_id != NEW.account_id
  )
BEGIN
  SELECT RAISE(ABORT, 'another account of this provider holds that display_label');
END;

CREATE TRIGGER trg_provider_accounts_one_default_on_replace
  BEFORE INSERT ON provider_accounts
  WHEN NEW.is_default = 1 AND EXISTS (
    SELECT 1 FROM provider_accounts AS held
    WHERE held.provider = NEW.provider
      AND held.is_default = 1
      AND held.account_id != NEW.account_id
  )
BEGIN
  SELECT RAISE(ABORT, 'another account of this provider is the default');
END;

CREATE TRIGGER trg_provider_accounts_credential_home_on_replace
  BEFORE INSERT ON provider_accounts
  WHEN EXISTS (
    SELECT 1 FROM provider_accounts AS held
    WHERE held.credential_home_path = NEW.credential_home_path
      AND held.account_id != NEW.account_id
  )
BEGIN
  SELECT RAISE(ABORT, 'another account holds that credential_home_path');
END;

-- The newest quota reading per account, limit and window length. One provider files two windows
-- under one limit identifier while another publishes several limits sharing a window length, so
-- the key is the identifier and the length together; a window sent with no length is keyed by its
-- label in the length's place.
CREATE TABLE provider_account_usage_windows (
  account_id    TEXT NOT NULL
                REFERENCES provider_accounts(account_id) ON DELETE CASCADE,
  -- The provider's own identifier, verbatim and untrusted; 'default' when the reading names none.
  -- No CHECK: the provider's limit set is open.
  limit_id      TEXT NOT NULL,
  window_mins   INTEGER,                        -- with the limit, which window the reading is
  label         TEXT,                           -- names the window where it has no length
  -- Not capped at 100: a provider may report over-consumption.
  used_percent  REAL NOT NULL CHECK(used_percent >= 0),
  resets_at     TEXT,                           -- NULL is unknown, never now
  last_reset_at TEXT,                           -- Last reported reset, retained across a NULL
  -- The ordering key: the later reading is current; source breaks exact ties.
  observed_at   TEXT NOT NULL,
  -- The account's generation when read. A home rebuild keeps these rows, so this stamp marks a
  -- reading from before it stale.
  observed_credential_generation INTEGER NOT NULL CHECK(observed_credential_generation >= 1),
  -- A whole-account read, which replaces the stored set, or what the provider pushes during a
  -- turn, which is merged.
  source        TEXT NOT NULL CHECK(source IN ({reading_sources})),
  CHECK(window_mins IS NOT NULL OR label IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX provider_account_usage_windows_key
  ON provider_account_usage_windows(account_id, limit_id, IFNULL(window_mins, label));

-- Keep one attempt for each metered window, even if a sparse read or a rebuild
-- removes the quota projection. Only a provider reading can confirm a new reset.
CREATE TABLE provider_account_window_attempts (
  account_id TEXT NOT NULL REFERENCES provider_accounts(account_id) ON DELETE CASCADE,
  credential_generation INTEGER NOT NULL CHECK(credential_generation >= 1),
  limit_id TEXT NOT NULL,
  -- IFNULL(window_mins, label) preserves the difference between 60 and '60'.
  window_key ANY NOT NULL CHECK(typeof(window_key) IN ('integer', 'text')),
  last_sent TEXT NOT NULL,
  PRIMARY KEY(account_id, limit_id, window_key)
) STRICT;

CREATE TRIGGER trg_provider_accounts_retire_window_attempts
  AFTER UPDATE OF credential_generation ON provider_accounts
  WHEN NEW.credential_generation != OLD.credential_generation
BEGIN
  DELETE FROM provider_account_window_attempts WHERE account_id = NEW.account_id;
  UPDATE provider_accounts
     SET token_check_pending_at = NULL, token_check_read_at = NULL, limits_read_at = NULL
   WHERE account_id = NEW.account_id;
END;

-- One row per usage reading. Session readings are keyed by the token event id. The observer
-- and drivers use a minted id for readings outside sessions. An account's spend survives a
-- session purge, so the table has no foreign key to the event log.
CREATE TABLE provider_account_usage_turns (
  turn_id         TEXT NOT NULL PRIMARY KEY,
  account_id      TEXT NOT NULL
                  REFERENCES provider_accounts(account_id) ON DELETE CASCADE,
  provider        TEXT NOT NULL,                  -- the account's provider, kept as written
  occurred_at     TEXT NOT NULL,                  -- the turn's instant; the by-day slice's key
  session_id      TEXT,                           -- NULL on a turn no session owns
  run_id          TEXT,
  model_id        TEXT,                           -- NULL groups as its own unattributed bucket
  -- Each NULL where the provider reported none; NULL is not zero.
  input_tokens          INTEGER,
  output_tokens         INTEGER,
  cache_read_tokens     INTEGER,
  cache_write_tokens    INTEGER,
  reasoning_tokens      INTEGER,
  -- A provider's turn price covers its readings together, including after the run ends.
  billing_thread_id     TEXT,
  billing_turn_id       TEXT,
  billing_account_plan  TEXT,     -- the plan as observed when the reading was written
  -- Original sign-in price rule, including searches. NULL when unknown or inapplicable.
  billing_uses_plan     INTEGER CHECK (billing_uses_plan IN (0, 1)),
  total_tokens          INTEGER,
  -- What a later repricing reads of the turn's request, each NULL where the provider named none.
  pricing_model_id  TEXT,     -- provider's price lookup id supplied on handoff to list pricing
  request_key       TEXT,     -- the provider's id of the request, shared by its rows
  speed             TEXT,     -- the request's speed tier, in the provider's word
  processing_region TEXT,     -- where the request was processed
  cache_write_extended_tokens INTEGER,  -- the cache write's share at the longer lifetime
  web_search_requests         INTEGER,  -- the web searches the request ran
  thread_speed      TEXT,     -- the thread's declared tier, which prices the helpers it spawned
  subagent_id       TEXT,     -- the helper the provider attributes the turn to
  -- Set when a request enters list repricing, including a sessionless request.
  is_held           INTEGER NOT NULL DEFAULT 0 CHECK(is_held IN (0, 1)),
  -- The start of the daemon whose live append wrote the row, in the stored form; NULL on a row a
  -- rebuild or the observer wrote.
  daemon_started_at TEXT,
  -- Whole micro-dollars and where they came from, set once when the turn is priced.
  cost_usd_micros INTEGER,
  cost_source     TEXT
                  CHECK(cost_source IS NULL OR cost_source IN ('providerReported', 'derivedExact')),
  observed_credential_generation INTEGER NOT NULL
                  CHECK(observed_credential_generation >= 1),
  CHECK ((cost_usd_micros IS NULL) = (cost_source IS NULL)),
  CHECK (run_id IS NULL OR session_id IS NOT NULL)
) STRICT;

-- Delayed prices and request handovers use the original provider turn.
CREATE INDEX idx_provider_account_usage_billing_turn
  ON provider_account_usage_turns(provider, billing_thread_id, billing_turn_id)
  WHERE billing_thread_id IS NOT NULL;
CREATE INDEX idx_provider_account_usage_turns_account_day
  ON provider_account_usage_turns(account_id, occurred_at);
CREATE INDEX idx_provider_account_usage_turns_account_model
  ON provider_account_usage_turns(account_id, model_id);
-- A request's rows by its key, so a request seen again after a restart is found without a scan.
CREATE INDEX idx_provider_account_usage_turns_account_request
  ON provider_account_usage_turns(account_id, request_key);
-- A session's rows by time, so the thread tier live at a helper's request is found without a scan;
-- the account indexes miss a session that moved accounts.
CREATE INDEX idx_provider_account_usage_turns_session_time
  ON provider_account_usage_turns(session_id, occurred_at);
-- The held requests' reads: the keys of the rows no figure names, and one key's rows by request
-- in turn order, with no sort.
CREATE INDEX idx_provider_account_usage_turns_unpriced
  ON provider_account_usage_turns(cost_usd_micros, provider, account_id, model_id, speed,
                                  processing_region, pricing_model_id, request_key, turn_id);

-- A result can name the pricing model after its immutable token event.
-- During a paged rebuild only, keep that fact until replay restores its row.
CREATE TABLE usage_rebuild_pricing (
  turn_id          TEXT PRIMARY KEY REFERENCES session_events(id) ON DELETE CASCADE,
  account_id       TEXT NOT NULL REFERENCES provider_accounts(account_id) ON DELETE CASCADE,
  session_id       TEXT NOT NULL,
  model_id         TEXT NOT NULL,
  pricing_model_id TEXT NOT NULL,
  is_held          INTEGER NOT NULL CHECK(is_held IN (0, 1))
) STRICT;

-- Each sighting of a request a provider sees more than once, kept apart from the usage rows, which
-- a session's rebuild clears and writes again: a record is the sightings sharing a record id, the
-- first one priced as a row and each later one, from another source, passed over as its mark.
-- Record ids are given in the order the records are written. Each sighting carries its record's
-- session and account, so a record leaves whole with a session's purge or an account's removal; a
-- record counting toward a run not yet ended for good leaves at that run's final state once its
-- account is gone. A record a request no session holds opened, charged as its account's spend
-- outside any session, carries no session and leaves with its account; a session's mark on it
-- carries that session and leaves with its purge.
CREATE TABLE usage_sightings (
  sighting_id  INTEGER PRIMARY KEY,
  record_id    INTEGER NOT NULL,
  match_key    TEXT NOT NULL,     -- the key every sighting of one request carries alike
  source       TEXT NOT NULL,     -- the source's wire word
  sighting_key TEXT,              -- the source's own id of the request, where it has one
  -- The session the record's first sighting was priced on; on a mark of a record no session
  -- opened, the session that marked it, so the mark leaves with that session's purge.
  session_id   TEXT,
  account_id   TEXT NOT NULL,     -- the account it was charged to
  -- The first sighting links to its usage row, a session event id or a sessionless row id.
  usage_row_id TEXT,
  -- A later sighting can identify an export's turn. The first keeps the original plan.
  billing_thread_id TEXT,
  billing_turn_id TEXT,
  billing_account_plan TEXT,
  -- On a record's first sighting outside any session, the tokens of the row no session owns
  -- that it charged, which a later sighting on a run counts.
  token_count  INTEGER CHECK(token_count IS NULL OR token_count >= 0),
  -- On a later sighting, the run its request's tokens count toward, set only where the record's
  -- row was the session's own or no session's and no other sighting set one, so a request counts
  -- toward one run.
  run_id       TEXT,
  UNIQUE (record_id, source)
) STRICT;
-- A key's records in their order, a source's own id once, a session's sightings for its purge,
-- and the sightings a run counts, each found without a scan; an account's removal, which is rare,
-- reads the whole table.
CREATE INDEX idx_usage_sightings_match ON usage_sightings(match_key, record_id);
CREATE UNIQUE INDEX idx_usage_sightings_row ON usage_sightings(usage_row_id)
  WHERE usage_row_id IS NOT NULL;
CREATE UNIQUE INDEX idx_usage_sightings_key ON usage_sightings(sighting_key)
  WHERE sighting_key IS NOT NULL;
CREATE INDEX idx_usage_sightings_session ON usage_sightings(session_id);
CREATE INDEX idx_usage_sightings_run ON usage_sightings(run_id) WHERE run_id IS NOT NULL;

-- The first source may have reported only the conversation. Complete that same row in
-- the mark's write. A rebuild reads the same identity back from the record.
CREATE TRIGGER trg_usage_sighting_turn AFTER INSERT ON usage_sightings
WHEN NEW.billing_turn_id IS NOT NULL
BEGIN
  UPDATE provider_account_usage_turns SET billing_turn_id = NEW.billing_turn_id
   WHERE turn_id = (SELECT usage_row_id FROM usage_sightings WHERE record_id = NEW.record_id
                     AND usage_row_id IS NOT NULL)
     AND billing_thread_id = NEW.billing_thread_id AND billing_turn_id IS NULL;
END;
"
    )
}
