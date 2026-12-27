//! The provider drivers' part of the daemon's schema. A run's binding to its provider and the
//! conversations a session left on its provider are truth no event holds: recovery resumes from
//! the binding, and the purge deletes every conversation left. The capability cache is a cache of
//! what each driver last reported, so a cold start answers without asking the driver. The record of
//! each provider's builds lists each build a provider moved to or has available. Every
//! provider-declared text column is bounded by the same constants its write checks.

use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN;
use sidekicks_contracts::provider::driver::tools::IdempotencyClass;
use sidekicks_contracts::provider::settings::PROVIDER_VERSION_MAX_LEN;
use sidekicks_store::database::schema::{SchemaPart, SchemaParts};
use sidekicks_store::database::sql_list::sql_list_of_every;

use crate::driver::capabilities::DriverCapabilityFlag;
use crate::output_validation::{CLI_VERSION_SEMVER_MAX_LEN, RESUME_HANDLE_MAX_LEN};

/// The worktrees' list, the provider drivers' own part, each provider's readings in each place and
/// the git folders' start records.
pub fn schema_parts() -> SchemaParts {
    sidekicks_workspace::git::worktree::schema::schema_parts()
        .with_part(SchemaPart::new(
            "provider_drivers",
            provider_drivers_schema_sql(),
        ))
        .with_part(crate::installation::schema_part())
        .with_part(crate::git_folder::start_record::schema_part())
}

// The provider drivers' tables and indexes.
fn provider_drivers_schema_sql() -> String {
    let capability_flags = sql_list_of_every::<DriverCapabilityFlag>();
    let idempotency_classes = sql_list_of_every::<IdempotencyClass>();
    let contract_version_check = format!(
        "length(contract_version) > 0 AND length(contract_version) <= \
         {PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN} AND instr(contract_version, char(0)) = 0"
    );
    let cli_version_raw_bound = printed_version_bound("cli_version_raw");
    let build_version_bound = printed_version_bound("version");
    let from_version_bound = printed_version_bound("from_version");
    let cli_version_columns = format!(
        "cli_version_raw     TEXT CHECK(cli_version_raw IS NULL OR ({cli_version_raw_bound})),
  cli_version_semver  TEXT
                      CHECK(cli_version_semver IS NULL OR (cli_version_raw IS NOT NULL
                        AND length(cli_version_semver) > 0
                        AND length(cli_version_semver) <= {CLI_VERSION_SEMVER_MAX_LEN}
                        AND instr(cli_version_semver, char(0)) = 0))"
    );
    format!(
        "
-- ---------------------------------------------------------------------------
-- Provider drivers: run bindings, left conversations, the capability cache and the builds.
-- ---------------------------------------------------------------------------
-- contract_version, resume_handle and the CLI version are provider-declared text. The `CHECK`
-- constraints bound what SQLite can express (length in code points, no NUL); the write checks the
-- same bounds and the semantic-version shape.
CREATE TABLE runtime_bindings (
  id                  TEXT PRIMARY KEY,
  run_id              TEXT NOT NULL,
  provider_name       TEXT NOT NULL,            -- the provider's open id
  contract_version    TEXT NOT NULL CHECK({contract_version_check}),
  -- A process may answer without identifying its version.
  {cli_version_columns},
  resume_handle       TEXT                      -- provider-owned opaque handle
                      CHECK(resume_handle IS NULL OR (length(resume_handle) > 0
                        AND length(resume_handle) <= {RESUME_HANDLE_MAX_LEN}
                        AND instr(resume_handle, char(0)) = 0)),
  -- JSON: the spawn-bound configuration realized at spawn, re-read by recovery to rebuild the
  -- resume request. Function legs are re-injected, never stored.
  spawn_config        TEXT NOT NULL DEFAULT '{{}}',
  runtime_metadata    TEXT NOT NULL DEFAULT '{{}}', -- JSON: provider-specific recovery data
  -- JSON: the tool servers the binding's process last reported, which a session with no process
  -- lists. Written only by a driver whose switch of a tool server is the project's; NULL for every
  -- other driver's binding and until the process first reports.
  reported_tool_servers TEXT,
  -- A continuation carries the first binding's id. A fresh conversation starts its own line.
  conversation_origin TEXT,
  -- The recovery question, original binding, request and conversation digests, and delivery phase.
  -- Cleared with settlement or retirement of the unused destination.
  recovery_hand_over  TEXT CHECK(recovery_hand_over IS NULL OR json_valid(recovery_hand_over)),
  created_at          TEXT NOT NULL,
  updated_at          TEXT NOT NULL
) STRICT;

CREATE INDEX idx_runtime_bindings_run ON runtime_bindings(run_id);
CREATE INDEX idx_runtime_bindings_origin ON runtime_bindings(coalesce(conversation_origin, id));
CREATE INDEX idx_runtime_bindings_pending ON runtime_bindings(run_id)
  WHERE recovery_hand_over IS NOT NULL;
CREATE INDEX idx_runtime_bindings_conversation ON runtime_bindings(provider_name, resume_handle)
  WHERE resume_handle IS NOT NULL;

-- Each conversation a session left on its provider: the one a fork moved it off, or the one a
-- restart's resume forked away from. Written in the same write as the binding's new resume handle;
-- the whole-session purge deletes each on its provider.
CREATE TABLE left_conversations (
  session_id           TEXT NOT NULL,
  provider_name        TEXT NOT NULL,
  provider_account_id  TEXT NOT NULL,           -- the account the conversation ran on
  conversation_id      TEXT NOT NULL            -- provider-owned, bounded as resume_handle is
                       CHECK(length(conversation_id) > 0
                         AND length(conversation_id) <= {RESUME_HANDLE_MAX_LEN}
                         AND instr(conversation_id, char(0)) = 0),
  left_at              TEXT NOT NULL,
  runtime_metadata     TEXT NOT NULL DEFAULT '{{}}' -- JSON: the original leg's recovery data
) STRICT;

-- A session fixes the execution place. Keep every claimant and distinguish a named home
-- from a fallback account, even when a payer changes or two stores reuse a native ID.
CREATE UNIQUE INDEX idx_left_conversations_identity ON left_conversations(
  provider_name, conversation_id, session_id,
  json_extract(runtime_metadata, '$.conversationHome') IS NULL,
  coalesce(json_extract(runtime_metadata, '$.conversationHome'), provider_account_id)
);
CREATE INDEX idx_left_conversations_session ON left_conversations(session_id);

-- One row per provider and flag, supported = 0 where the driver does not declare it. The reader
-- refuses a cache whose row set is not exactly the flag set, so a refresh writes every flag.
CREATE TABLE driver_capabilities (
  provider_name     TEXT NOT NULL,
  capability_flag   TEXT NOT NULL CHECK(capability_flag IN ({capability_flags})),
  supported         INTEGER NOT NULL DEFAULT 0 CHECK(supported IN (0, 1)),
  refreshed_at      TEXT NOT NULL,
  PRIMARY KEY (provider_name, capability_flag)
) STRICT;

-- Each tool's idempotency class as the driver declared it, so the capability result is rebuilt
-- without asking the driver; recovery never branches on it.
CREATE TABLE driver_tools (
  provider_name      TEXT NOT NULL,
  tool_name          TEXT NOT NULL,
  idempotency_class  TEXT NOT NULL CHECK(idempotency_class IN ({idempotency_classes})),
  description        TEXT,
  refreshed_at       TEXT NOT NULL,
  PRIMARY KEY (provider_name, tool_name)
) STRICT;

-- The parent of the capability cache per provider: the advertised contract version, so a cold
-- start rebuilds the capability result without the driver. A NULL CLI version is a cache miss; the
-- version is never invented.
CREATE TABLE driver_contract_meta (
  provider_name       TEXT PRIMARY KEY,
  contract_version    TEXT NOT NULL CHECK({contract_version_check}),
  {cli_version_columns},
  -- Every capability refresh, and the refresh of the CLI version alone, so it may lead
  -- driver_capabilities.refreshed_at.
  refreshed_at        TEXT NOT NULL
) STRICT;

-- The record of each provider's builds: one row per provider and build. A row with a from_version
-- is a build the provider's command moved to; one without is a build only available. A provider's
-- next build takes the place of its earlier rows. A retired row is listed no more and stays, so the
-- same build named again lists nothing.
CREATE TABLE provider_builds (
  provider_name  TEXT NOT NULL,
  version        TEXT NOT NULL CHECK({build_version_bound}), -- as the command printed it
  from_version   TEXT CHECK(from_version IS NULL OR ({from_version_bound})),
  recorded_at    TEXT NOT NULL,
  retired_at     TEXT,
  PRIMARY KEY (provider_name, version)
) STRICT;
"
    )
}

/// A printed version's bound on `column`, a SQL condition for a `CHECK`: within the wire's bound in
/// code points, no NUL.
pub(crate) fn printed_version_bound(column: &str) -> String {
    format!(
        "length({column}) > 0 AND length({column}) <= {PROVIDER_VERSION_MAX_LEN} \
         AND instr({column}, char(0)) = 0"
    )
}
