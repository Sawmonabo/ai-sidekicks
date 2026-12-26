# Provider Account Tables (Plan-023)

The provider account tables of the daemon's one SQLite schema. The [Local SQLite Schema](local-sqlite-schema.md) holds its pragmas, its conventions and every other area.

Machine-local registry of the provider accounts this machine may execute against, for [Spec-025](../../specs/025-provider-accounts-and-credential-homes.md). One row per registered account. The table stores **no credential material of any kind** — no token, no refresh token, no cookie, no keychain payload. Providers manage interactive logins in the account's credential home. The daemon stores pasted tokens and API keys in the keychain under the account id.

Before replacing a pasted credential, the daemon commits `token_replacement_pending` on its row. While that mark stands, readers report the credential as unavailable, including after restart. The registry retains the previous health reading for rollback and reports `indeterminate` with no observation time. The account stays registered and the startup sweep keeps its item. Accepting the replacement clears the mark in the same transaction that advances the generation and records the status, name and billing mode. A verified rollback restores the previous mark. A confirmed deletion clears it with the sign-out record. An interrupted or unverified replacement leaves the mark for a fresh replacement or sign-out.

A restore keeps the destination registry's mark. A pasted account found only in the backup starts with access blocked. The person can supply a fresh token or key under the restored account id.

`account_id` is daemon-minted, opaque, and immutable. It is deliberately **not** derived from credential material, an email address, or any provider-side subject identifier: those rotate, and an identity that rotates cannot key historical spend. `credential_generation` is a monotonic integer bumped at every credential-home lifecycle transition (initial authentication, re-authentication, revocation, home rebuild). The pair `(account_id, credential_generation)` is the account-scoped reading key — a quota reading or usage-limit signal taken under one generation must not be read as current after a re-authentication, which is exactly what the generation makes detectable.

```sql
-- Owner: Plan-023
CREATE TABLE provider_accounts (
  account_id            TEXT NOT NULL PRIMARY KEY,  -- daemon-minted opaque immutable identity; never derived from credential material (Spec-025 §Account identity and credential generation). A NULL identity would key nothing — `(account_id, credential_generation)` would be unmatchable, the child table's `ON DELETE CASCADE` would never fire for it, and the credential home derived from it could not be attributed back — and a `STRICT` table's PRIMARY KEY column cannot hold NULL, which the explicit `NOT NULL` states.
  provider              TEXT NOT NULL,  -- the open provider id, with no CHECK: the service checks it against the registered drivers wherever a request or a provider message brings one in, and a stored row keeps it as written, so an account of a provider the app no longer has stays readable and is never resolved for a run
  display_label         TEXT,  -- the name the person typed, present only on an account added from a pasted token or API key, where it is required; NULL on every other account, which its provider-reported identity names (Spec-025 §The account registry). Treated as personal data. Unique per provider by its fold, by the index below, and renamed only where one is carried
  display_label_folded  TEXT,  -- the full Unicode case fold of `display_label`, written by the store with the contracts' name fold (`crates/sidekicks-contracts/src/name_fold.rs`) on every insert and rename, the fold whose TypeScript twin, `foldName` in `crates/sidekicks-contracts/js/src/name-fold.ts`, the screen's own check calls, both held to one case table, so the table and the screen never disagree on whether two names match; NULL exactly where `display_label` is. A stored fold rather than SQLite's `NOCASE`, which folds only ASCII, for the reason [Agent Definition Tables](local-sqlite-agent-definition-tables.md) gives for `name_folded`
  credential_home_path  TEXT NOT NULL,  -- absolute path to this account's isolated credential home; the daemon constructs the spawn environment from it and never inherits ambient provider credentials (I-023-4)
  -- Directory identities for the managed home and any separate credential store.
  -- A missing identity authorizes no access. The record contains no credentials.
  credential_home_identity TEXT CHECK(credential_home_identity IS NULL
                                      OR json_valid(credential_home_identity)),
  -- Each distribution and its private local folder identity, in order of first use.
  -- The guest records the folder and parent in its private mint before publication.
  -- After preparation, the host records them only if the registration, credential
  -- generation and earlier placements still match. The guest then clears its mint.
  -- Only distribution names are exposed to clients.
  distribution_homes    TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(distribution_homes)),
  credential_generation INTEGER NOT NULL DEFAULT 1
                        CHECK(credential_generation >= 1),  -- monotonic, starts at 1; bumped at every credential-home lifecycle transition (I-023-2). The CHECK makes the floor enforced rather than asserted: a zero or negative generation sorts BEFORE a freshly registered account, so a reading stamped with one would read as newer than the account it describes and invert the staleness comparison the stamp exists for. A fractional generation never reaches the column: a `STRICT` INTEGER column stores `2.0` and `'3'` as integers and refuses `1.5`, so a monotonic counter cannot become divisible.
  token_replacement_pending INTEGER NOT NULL DEFAULT 0 CHECK(token_replacement_pending IN (0, 1)),
  billing_mode          TEXT NOT NULL
                        CHECK(billing_mode IN ('subscription', 'metered', 'unknown')),  -- how this account is charged; `unknown` is the honest-absence arm, never a synonym for metered; drives cost labeling, never cost derivation (Spec-025 §Billing mode)
  is_default            INTEGER NOT NULL DEFAULT 0
                        CHECK(is_default IN (0, 1)),  -- the provider's CURRENT account: the one a new run starts on, and the one a press on the Providers page moves, which carries every running session on that provider that is not pinned to an account with it (Spec-025 §Moving a session to another account). Exactly one per provider, enforced by the partial unique index below. The column keeps the `default` spelling the wire keeps in `isDefault`, so the flag has one name across the schema and the payloads
  health_state          TEXT
                        CHECK(health_state IS NULL OR health_state IN ('authenticated', 'reauthRequired', 'homeMissing', 'indeterminate')),  -- the STORED outcome of the last validation of this account: the sign-in reading of the account's limits read together with the credential-home observation taken at that same moment. NULL until a probe has ever been taken, which the wire renders as `indeterminate` — NOT as a failure and never as authenticated (I-023-8, I-023-9). This is the column the readiness projection reads; a registry read never re-derives it, so a read spawns no provider process and opens no credential file (Spec-025 §Machine provider readiness and the sign-in handoff).
  health_observed_at    TEXT,  -- RFC 3339 UTC of the observation `health_state` records, written by the same act. NULL exactly when `health_state` is NULL, so the pair is set and cleared together; surfaced as `ProviderReadiness.observedAt` so a caller can apply its own age test. Deliberately NOT `updated_at`, which is NOT NULL and moves on any row mutation — a relabel would report the person's display-label edit as a fresh authentication observation.
  known_health_state    TEXT
                        CHECK(known_health_state IS NULL
                          OR (known_health_state IN ('authenticated', 'reauthRequired', 'homeMissing', 'indeterminate')
                              AND known_health_state != 'indeterminate')),  -- the state of the last reading that COULD tell, never `indeterminate`; NULL until a reading told. It is what a crossing is judged against: a reading that says `authenticated` where this does not, or anything but `authenticated` where this does, crosses, and a crossing from a deliberate probe or sign-in status read bumps `credential_generation`. A completed login on a registered account advances the generation once, including when its final status is signed out, unnamed or unavailable. It replaces the previous identity and clears the old limits, credits and refresh timestamp. A background reading never advances it. A reading that cannot tell (`indeterminate`) crosses nothing and leaves this as it was, so a reading that could not tell between two that could never reads as a crossing; a NULL compares as not signed in, so the first signed-in reading crosses in. A home reset sets it to the reset's own state with the bump it always makes
  observed_auth_mode    TEXT
                        CHECK(observed_auth_mode IS NULL OR observed_auth_mode IN ('oauthSubscription', 'oauthToken', 'apiKey', 'external', 'none', 'unknown')),  -- the authentication mode the provider's OWN status surface reports for this home, OBSERVED and never assumed (Spec-025 §Non-interactive token registration). NULL until observed; `unknown` is the distinct arm for "observed, but the provider named a mode this daemon does not recognize" — a tolerant arm so a vendor adding a mode does not fail an observation closed. `oauthToken` is the ADR-026 D2 class and is what admits a token-mode account; the token VALUE is not here and is in no column of any table (Spec-025 §State And Data Implications).
  last_refresh_observed_at TEXT,  -- RFC 3339 UTC of the most recent credential refresh the daemon has OBSERVED to have completed for this home, read from the provider's own durable marker where it publishes one. NULL = not observed, never "fine". Drives the freshness reading. The daemon never touches the credential itself: what renews a login is the provider's own code running inside its own home, which the limits read on one leg causes as that provider's own side effect, and a renewal there is no lifecycle transition — it moves this column and never `credential_generation` (Spec-025 §Credential-home health observation).
  logged_in_at          TEXT,  -- RFC 3339 UTC of the moment this home's credential was ISSUED. A brokered sign-in records the observed completion here when the status read confirms authentication. A signed-out or unavailable reading after completion clears this field. On a token-mode registration it is the token's ISSUANCE time — read from the provider's own status surface where it publishes one, else supplied explicitly by the person — and is NOT the registration time: a token is minted out of band and may be registered months later, so anchoring here to registration would shift the horizon forward by the token's pre-registration age and could report a credential as good after it had expired. Where no issuance anchor exists the column stays NULL and the estimate renders as unknown; it is never defaulted to `created_at`. NULL also for a home imported by a registration that neither signed in nor supplied a token. The re-login horizon derived from it is MODE-DISPATCHED and is an ESTIMATE, never a fact: the interval belongs to the provider's issuance policy, which the daemon does not control and cannot verify.
  -- Provider-REPORTED account identity, surfaced by a health observation. This IS an account's
  -- identity on every surface that names one — the address, the plan as the provider itself names it,
  -- and the organization where the plan has one — and only an account added from a pasted token or
  -- API key carries a typed `display_label` beside it: one address can hold two accounts on
  -- different plans, so the plan and the organization are part of telling them apart rather than
  -- decoration around an invented name. Nullable and independently so: a provider may report any
  -- subset, and an absent value stays absent rather than defaulting. A later
  -- observation REPLACES these values (Spec-020 §PII Data Map, `provider_accounts` row); they are
  -- never logged, never evented, and never carried on an error.
  observed_account_email     TEXT,
  observed_account_plan      TEXT,  -- the provider's own word for the plan, verbatim; distinct from billing_mode, which says how the account is paid for rather than which plan it is on
  observed_account_org_id    TEXT,
  observed_account_org_name  TEXT,
  removal_intent        INTEGER NOT NULL DEFAULT 0
                        CHECK(removal_intent IN (0, 1)),  -- the durable half of the cross-store removal protocol (Spec-025 §Non-interactive token registration). The registry row and the token's credential-store item are SEPARATE DURABILITY DOMAINS — SQLite and the operating system's credential store commit independently — so removal marks intent here FIRST, then destroys the secret, then deletes the row. A crash mid-sequence therefore strands a row already marked unusable rather than a live credential nobody can see. Admission REFUSES any account whose row is intent-marked, and daemon-start reconciliation completes every marked row and destroys every token item matching no row. Not a status enum: the row's other states are already carried by `health_state`, and folding removal into that column would let an observation overwrite an in-flight removal.
  probe_enabled         INTEGER NOT NULL DEFAULT 1
                        CHECK(probe_enabled IN (0, 1)),  -- per-account opt-out for the background health observer (Spec-025 §Credential-home health observation). Default-on, because an account nobody observes is an account whose stored reading silently ages; durable rather than in-memory, so a restart does not resume observing an account the person silenced. Opting out suppresses the OBSERVER only: the deliberate probe verb and spawn validation still write the pair, because both are acts the person or a run explicitly asked for.
  read_hold_rung        INTEGER NOT NULL DEFAULT 0
                        CHECK(read_hold_rung >= 0),  -- the limits read's step on its throttle ladder (Spec-025 §Credential-home health observation): 0 when the last read answered, one step up for each read the provider throttled or refused since, the steps holding the next read ten minutes, twenty, forty, then an hour. Durable rather than in-memory, so a daemon restart resumes the hold where it stood instead of reading at once or starting the ladder over, and on the account's own row, so it goes with the account and needs no second delete. A step outlives its hold: it falls back to 0 only when a read answers.
  read_held_until       TEXT,  -- RFC 3339 UTC when the latest hold ends; NULL until a read is first held. While it lies ahead the probe verb answers with the wait rather than reading; once it has passed, the next read runs and its answer moves `read_hold_rung`
  limits_read_at        TEXT,  -- RFC 3339 UTC when the last complete limits read was taken. NULL before the first and for sparse readings. Each stored window on the same credential generation reads back as read no earlier than this (`provider.account.list` takes the later of the two), and a read that changed no window writes only this column, never a `usage.rateLimit.updated` event: the read's time is state, not history, so the screen's `read <time>` stays current without the log growing every few minutes. A rebuild of the window readings leaves it, since it lives on the registry's row
  reset_credits_available INTEGER
                        CHECK(reset_credits_available IS NULL OR reset_credits_available >= 0),  -- a Codex account's redeemable limit resets, `rateLimitResetCredits.availableCount` from its last limits read, which carries the count even with the separate reset-credit detail lookup skipped (Spec-025 §Per-limit provider quota). NULL where the read carried none or on a Claude Code account, which the surface reads as `Check availability`, never as none
  window_start_enabled  INTEGER NOT NULL DEFAULT 1
                        CHECK(window_start_enabled IN (0, 1)),  -- per-account switch for the one smallest turn the daemon spends at each window reset so the new window's clock starts then (Spec-025 §Credential-home health observation; `windowStartEnabled` on the wire). Default-on, and it sits UNDER `probe_enabled` rather than beside it: switching this off leaves the limits read running on its cadence, and switching `probe_enabled` off leaves this inert, so an account silenced for the observer spends nothing at a reset.
  wake_for_window_start_enabled INTEGER NOT NULL DEFAULT 0
                        CHECK(wake_for_window_start_enabled IN (0, 1)),  -- wake the machine for a window that resets while it sleeps; does nothing while `window_start_enabled` is 0
  window_start_sent_at  TEXT,  -- RFC 3339 UTC when the daemon last spent a turn that starts the account's closed windows (the window start, or a pasted Claude token's read by a turn); NULL before the first. A window whose reset lies before it was started by that turn, and a window with no reset remains started until a read reports another reset and it passes, so a restart or a second trigger never spends a second turn on one reset
  memory_import_outcome TEXT
                        CHECK(memory_import_outcome IS NULL
                          OR memory_import_outcome IN ('imported', 'nothingToImport')),  -- the account's one memory import: NULL until it runs, then `imported` with its count and time, or `nothingToImport` with neither. The outcome is kept, and a repeat is refused
  memory_import_count   INTEGER
                        CHECK(memory_import_count IS NULL OR memory_import_count >= 1),  -- how much an `imported` outcome copied
  memory_imported_at    TEXT,  -- RFC 3339 UTC of an `imported` outcome
  created_at            TEXT NOT NULL,
  updated_at            TEXT NOT NULL,
  -- The stored observation is a PAIR, and the pair is enforced rather than asserted: a reading with
  -- no observation time cannot answer `observedAt`, and an observation time with no reading is a
  -- timestamp for nothing. Either half-populated row would make the readiness projection serve an
  -- incoherent observation, so the database refuses both instead of leaving it to every writer.
  CHECK ((health_state IS NULL) = (health_observed_at IS NULL)),
  -- An import that copied something has its count and time; no other outcome has either.
  CHECK ((memory_import_outcome IS 'imported')
    = (memory_import_count IS NOT NULL AND memory_imported_at IS NOT NULL)),
  CHECK ((memory_import_count IS NULL) = (memory_imported_at IS NULL)),
  -- A typed name and its fold are written together, so the unique index never misses a name.
  CHECK ((display_label IS NULL) = (display_label_folded IS NULL))
) STRICT;

-- Exactly one current account per provider (I-023-5) — the flag this schema calls `is_default` and
-- every surface calls the current account, one fact under two words. A partial unique index rather
-- than application-level enforcement: two concurrent `provider.account.current.update` calls racing on
-- the same provider would both read "no other one" and both write one, and the resulting ambiguity
-- would be resolved silently at the next spawn by whichever row sorted first — binding a run, and
-- its spend, to an account the person did not choose, and leaving a press that moves live sessions
-- with two destinations. The database refuses the second writer instead.
CREATE UNIQUE INDEX provider_accounts_one_default_per_provider
  ON provider_accounts(provider)
  WHERE is_default = 1;

-- Exactly one account per credential home, across every provider (I-023-7). Two rows sharing a
-- home share its credentials: the daemon builds each spawn environment from this path, so a
-- duplicate reduces per-account isolation to a naming convention — one account's re-authentication
-- rewrites the other's credentials in place, and spend keyed to two identities is drawn from one.
-- Deliberately NOT scoped per provider: two providers pointed at one home is the same collision,
-- and the path is what the spawn environment carries either way. The database refuses the second
-- writer instead.
CREATE UNIQUE INDEX provider_accounts_unique_credential_home
  ON provider_accounts(credential_home_path);

-- One typed name per provider, compared by its fold, where a name is present: a second account of
-- one provider with the same name is unrepresentable, and a register or rename that would make one
-- is refused `provider.account.displayLabelTaken`.
CREATE UNIQUE INDEX provider_accounts_unique_display_label
  ON provider_accounts(provider, display_label_folded)
  WHERE display_label_folded IS NOT NULL;

-- A typed name is renamed only on an account that carries one: an account its provider names never
-- gains one, and a pasted-token account never loses its.
CREATE TRIGGER trg_provider_accounts_display_label_kept
  BEFORE UPDATE OF display_label ON provider_accounts
  WHEN (OLD.display_label IS NULL) != (NEW.display_label IS NULL)
BEGIN
  SELECT RAISE(ABORT, 'display_label is renamed only on an account that carries one');
END;

-- The table's rules against INSERT OR REPLACE, which deletes every row it collides with instead of
-- refusing, fires no UPDATE trigger and cascades the delete to the account's quota readings
-- (sqlite.org/lang_conflict.html). Refused before the insert: one that names an account already
-- held, which is changed by UPDATE so the rules above see it, and one that collides with another
-- account on a unique index (its default mark, its credential home or its typed name), which
-- REPLACE would answer by deleting that account. A plain INSERT meets the same refusal; an UPDATE
-- still meets the indexes.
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
```

The newest quota reading per account, limit and window length. A provider's quota standing is **not one window**: one pinned provider publishes **several distinct limits at a time, more than one of them over the same window length**, so a key of `(account, window length)` cannot hold them — the ones sharing a length would overwrite each other and the survivor would depend on arrival order. The limit identifier is therefore the key and the window length is an attribute of the reading, not part of its identity. Holding the newest reading durably is what lets a client that connects after a reading was taken render quota standing without waiting for the next one.

```sql
-- Owner: Plan-023
CREATE TABLE provider_account_usage_windows (
  account_id    TEXT NOT NULL
                REFERENCES provider_accounts(account_id) ON DELETE CASCADE,  -- a window reading has no meaning without its account; deregistering an account takes its readings with it
  limit_id      TEXT NOT NULL,  -- the provider's own limit identifier, carried verbatim as an untrusted provider-adjacent string. A reading that names no limit takes the reserved value 'default', so a provider publishing a single window needs no special case and the single-window shape stays valid as the degenerate case (Spec-025 §Per-limit provider quota). NOT enumerated by a CHECK: the provider's limit set is an open, versioned vocabulary and a closed CHECK would fail a reading closed the moment a vendor adds a window.
  window_mins   INTEGER,  -- the reading's window length in minutes, NULL where the provider sent none, part of the key: one limit identifier publishes up to two windows at once (Codex's primary and secondary), so a key without it keeps only one. The length names the window; its position in the provider's reply never does (Spec-025 §Per-limit provider quota).
  label         TEXT,  -- the provider's own display label for this window where it publishes one, or the name a window sent with no length is drawn by (Codex's `Usage` and `Secondary usage`), which keys it in the length's place; NULL otherwise. Never parsed.
  used_percent  REAL NOT NULL
                CHECK(used_percent >= 0),  -- utilization at `observed_at`. NOT capped at 100: a provider may report over-consumption against a soft limit, and clamping would silently misreport it. The renderer clamps for display; the store records what was observed.
  resets_at     TEXT,  -- RFC 3339 UTC when this window resets, where the provider supplies it; NULL where it does not. NULL means unknown, never "now" and never "never".
  last_reset_at TEXT,  -- Last reset reported on this credential generation. A read omitting the reset keeps it for scheduling alone.
  observed_at   TEXT NOT NULL,  -- RFC 3339 UTC of the reading. This is the ordering key: where two readings key alike the later `observed_at` is current, and `source` breaks only exact ties. Ordering by arrival or by a source preference would let a stale reading mask real consumption.
  observed_credential_generation INTEGER NOT NULL
                CHECK(observed_credential_generation >= 1),  -- the account's `credential_generation` when this reading was taken, mirroring the member the account-scoped quota event already carries. Signing out keeps these rows because the provider's quota window continues. A consumer uses the generation to show a reading from before sign-out as stale (Spec-025 §Per-limit provider quota). A generation change invalidates the health pair on the parent row. The CHECK carries the same floor the parent row's `credential_generation` and the wire's `CredentialGeneration` type both enforce, so the stamp cannot be written outside the range of the values it claims to compare against: a stamp below 1 names a generation that never existed, matches no account state, and would render its reading permanently stale rather than legibly refusing at write time. Like the parent's column it is a `STRICT` INTEGER, so a fractional stamp, which would place the reading between two generations, is refused at write.
  source        TEXT NOT NULL
                CHECK(source IN ('probe', 'run')),  -- which sanctioned source produced the reading: a deliberate read of the provider's own limits surface, or the account-scoped quota event emitted from real traffic. The background health observation is not a third value because it is not a third provenance: it performs the same deliberate read on its cadence, as another caller of it, and its readings record as 'probe' (Spec-025 §Credential-home health observation). The two values differ in COMPLETENESS, which is what consumers key on: a 'probe' reading is a whole-account read and replaces that account's stored set, while a 'run' reading is sparse and merges into it, pruning nothing it does not name.
  CHECK(window_mins IS NOT NULL OR label IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX provider_account_usage_windows_key
  ON provider_account_usage_windows(account_id, limit_id, IFNULL(window_mins, label));  -- the window's name is its length, or its label where it has none
```

Spend joins to an account through the run wherever a run exists: a provider run carries the server-stamped `admittedProviderAccountId` on its `agent.run.queued` admission record. **Two** usage kinds carry account identity directly, and both for the same reason — a figure that belongs to an account rather than to a run. `usage.rateLimit.updated` does because provider quota is account-scoped and has no run to join through, and `usage.tokenCount.recorded` does because a turn can be spent on an account with no session at all (the window start, Spec-025 §Credential-home health observation) and because the per-turn projection below is keyed on the account rather than on the run. User identity stays off every usage row either way.

One row per turn, so the figures the person reads per account can be sliced by a day and by a model. It is a **projection** of the per-turn usage event ([Spec-005 §Usage Telemetry](../../specs/005-session-event-taxonomy-and-audit-log.md#usage-telemetry-usagetelemetry)), with the turns no session owns written by the observer directly, and not a second accountant: the same events feed it and feed the in-memory committed-spend fold, it is rebuilt like every other projection, and every figure it answers is served through the one committed-spend accessor. What it adds over the fold is an **axis**, not a second arithmetic — a running total cannot be cut by a day or a model it never kept ([Spec-025 §State And Data Implications](../../specs/025-provider-accounts-and-credential-homes.md#state-and-data-implications)).

```sql
-- Owner: Plan-023
CREATE TABLE provider_account_usage_turns (
  turn_id         TEXT NOT NULL PRIMARY KEY,  -- the `usage.tokenCount.recorded` event's id for a session's turn; a daemon-minted id for a turn no session owns (the window start, a pasted Claude token's read), which the observer writes directly because no event records it. Keying a session's turn on its event makes the projector idempotent, so a rebuild re-projects each event row exactly once and keeps the others. Deliberately NO foreign key to `session_events`: a session purge deletes that log's rows, and tying the figures to those rows would let the purge reach an account's spend history — the figures outlive the rows they were derived from, and what a rebuild can no longer see it does not invent.
  account_id      TEXT NOT NULL
                  REFERENCES provider_accounts(account_id) ON DELETE CASCADE,  -- a turn's figures have no meaning without the account that paid for them; deregistering an account takes its usage rows with it, exactly as it takes its window readings
  provider        TEXT NOT NULL,  -- the open provider id, kept as written with no CHECK, as on the registry. Held on the row rather than joined from the account so a provider-wide slice reads one table, and it is the account's provider by construction
  occurred_at     TEXT NOT NULL,  -- RFC 3339 UTC of the turn, carried from the source event's envelope. This is what the by-day slice groups on; the day boundary is the reader's, never baked in here
  session_id      TEXT,  -- the session whose run spent this turn. NULL for a turn NO session owns -- the window-start turn Spec-025 spends on an account outside every session -- so the account's own totals include it and no session's receipt does. No foreign key, for the reason the event log's own `session_id` carries none
  run_id          TEXT,  -- the run within that session. NULL exactly where `session_id` is NULL, and also where the provider attributed the turn no further than the session
  model_id        TEXT,  -- the model the turn ran on, as the provider names it. This is what the by-model slice groups on; NULL where the provider attributed usage no further than the run, and a NULL groups as its own unattributed bucket rather than being folded into another model
  input_tokens          INTEGER,
  output_tokens         INTEGER,
  cache_read_tokens     INTEGER,
  cache_write_tokens    INTEGER,
  reasoning_tokens      INTEGER,  -- the five counts, each NULL where the provider reported none. NULL is NOT zero: a provider may report fewer than five (Codex reports all five per turn, Claude Code what its per-model usage block carries), so coalescing an unreported count to zero would present a partial reading as a complete one. Taken from the carrier that is complete on each leg -- on the Claude leg the result frame's PER-MODEL block, never its top-level one, which counts the outer loop alone and undercounts as soon as helper conversations run.
  request_key     TEXT,  -- the provider's id of the request the turn belongs to, shared by every row of that request: Claude Code's `message.id`, and on a turn's confirming row the turn's last message's. NULL where the provider names none, and then the row is its own request. A request seen again after a restart is looked up by this key
  speed           TEXT,  -- the speed tier the request ran at, in the provider's word, kept as given; NULL where it gave none, which prices at the standard rates
  processing_region TEXT,  -- the region the request was processed in, in the driver's region word; NULL where it ran in no named region (Claude Code's `inference_geo` `global`, null or absent), which takes no region multiplier
  cache_write_extended_tokens INTEGER,  -- the part of `cache_write_tokens` written at the longer cache lifetime, which prices at its own rate; NULL where the provider gave no split
  web_search_requests INTEGER,  -- the web searches the request ran, each priced at the model's per-search rate; NULL where the provider reported none
  thread_speed    TEXT,  -- the speed tier the turn's thread declared when the reading was taken, which prices the requests of helpers that thread spawned; NULL where none was declared
  subagent_id     TEXT,  -- the provider's own id of the helper the turn is attributed to, so a helper's request is priced and shown on the agent it belongs to; NULL for the lead's own turns
  is_held         INTEGER NOT NULL DEFAULT 0
                  CHECK(is_held IN (0, 1)),  -- set once the turn's driver left its request unpriced and handed it to the repricing, and on a window-start turn no session owns, which is a whole request when written. The repricing reads a row only once it is marked or when another daemon start wrote it (`daemon_started_at`), so a request the live path is still metering is never priced twice; a row an earlier start wrote needs no mark, since no live path holds it any more
  daemon_started_at TEXT,  -- the start of the daemon whose live append or observer wrote the row, in the stored form, compared by equality and never by order, so a clock step cannot move a row across it; NULL only on a row a projection rebuild wrote, which the repricing reads as another start's
  cost_usd_micros INTEGER,  -- integer micro-dollars; NULL = no figure yet, which is a different fact from a cost of zero and renders as no figure at all. Every turn is priced: from the provider's own figure where it reports one with a known cost basis (Claude Code's, where its basis reads list or managed), and otherwise from the daemon's price table, matched by the model's exact id (Codex, which reports no cost, and a Claude Code model whose basis reads unknown). A row lands with its exact tokens and no figure, and its figure and `cost_source` are set once when the price table prices it, never repriced; a turn on a model the price table does not carry yet keeps its tokens with no figure until a fetch carries that model, and a turn whose provider's rule reads the account's sign-in kind keeps it until that kind is known
  cost_source     TEXT
                  CHECK(cost_source IS NULL OR cost_source IN ('providerReported', 'derivedExact')),  -- where the figure came from: the provider's own figure, or the daemon's price table by exact model id; the same vocabulary the source event carries. Provenance is REUSED and not re-enumerated here: a second spelling of where a number came from is a second answer to one question
  observed_credential_generation INTEGER NOT NULL
                  CHECK(observed_credential_generation >= 1),  -- the account's `credential_generation` when the turn was metered, mirroring the member the account-scoped quota event and the window readings both carry, with the same floor: a stamp below 1 names a generation that never existed. Its `STRICT` INTEGER type refuses a fractional stamp, which would sort between two whole generations.
  CHECK ((cost_usd_micros IS NULL) = (cost_source IS NULL)),  -- a figure always names where it came from, and a provenance with no figure is a source for nothing; an unlabeled number is the one thing the app never draws as money
  CHECK (run_id IS NULL OR session_id IS NOT NULL)  -- a run belongs to a session, so a row naming a run and no session describes a turn that cannot exist
) STRICT;

-- Five reads, each served by its own index, and nothing reads this table by any other shape: the account surface's slices by day and by model, a request's rows by its key, a session's rows by time, and the held requests' rows no figure names yet.
CREATE INDEX idx_provider_account_usage_turns_account_day
  ON provider_account_usage_turns(account_id, occurred_at);
CREATE INDEX idx_provider_account_usage_turns_account_model
  ON provider_account_usage_turns(account_id, model_id);
-- A request's rows by its key, so a request seen again after a restart is found without a scan.
CREATE INDEX idx_provider_account_usage_turns_account_request
  ON provider_account_usage_turns(account_id, request_key);
-- A session's rows by time, so the thread tier live when a helper's request ran is found without a scan; the account indexes miss a session that moved accounts.
CREATE INDEX idx_provider_account_usage_turns_session_time
  ON provider_account_usage_turns(session_id, occurred_at);
-- The held requests' reads: the distinct keys of the rows no figure names, read from the index alone at start, and one key's rows a page at a time in request order. The figure leads so both reads stay inside the index.
CREATE INDEX idx_provider_account_usage_turns_unpriced
  ON provider_account_usage_turns(cost_usd_micros, provider, account_id, model_id, speed, processing_region, request_key, turn_id);
```

Rows are appended, each live append's and each window-start turn's with its daemon start; an unpriced row's held mark is set once when its driver hands its request over (a window-start turn's at its write), its cost and its source once when the price table prices it, and nothing else on a row changes. A provider's own usage history, where it publishes one, is drawn **beside** this table with the vendor named and is never reconciled into it: two accountants counting the same tokens differently is what one source of truth exists to prevent.
