//! The agents' part of the daemon's schema: one row per agent in a session, at the binding it runs
//! on now, with the switch it has pending and the briefs its earlier switches carried.

use sidekicks_store::database::schema::{SchemaPart, SchemaParts};

/// The runs' list and the agents' own part.
pub fn schema_parts() -> SchemaParts {
    crate::run::schema::schema_parts().with_part(SchemaPart::new("agents", AGENTS_SCHEMA_SQL))
}

/// Writes `agent_id`'s `agents` row in `session_id`, bound to `provider` on the test model, on
/// `connection`, as a test's lead stands once its log is projected. Panics where the write fails.
#[cfg(any(test, feature = "test-support"))]
pub fn insert_test_agent_row(
    connection: &rusqlite::Connection,
    session_id: &sidekicks_contracts::session::id::SessionId,
    agent_id: &sidekicks_contracts::agent::definition::AgentId,
    provider: &str,
) {
    let now = sidekicks_contracts::wire::instant::WireInstant::now();
    connection
        .execute(
            "INSERT INTO agents (id, session_id, name, provider_name, model_id, created_at,
               updated_at)
             VALUES (?1, ?2, 'lead', ?3, 'test-model', ?4, ?4)",
            rusqlite::params![
                agent_id.text().as_str(),
                session_id.text().as_str(),
                provider,
                now.as_str(),
            ],
        )
        .expect("the test writes the agent's row");
}

const AGENTS_SCHEMA_SQL: &str = "
-- One row per agent in a session, rebuilt from session.created, agent.run.queued and
-- agent.providerBinding.changed; pending_switch is the daemon's own, which a rebuild keeps.
CREATE TABLE agents (
  id                          TEXT PRIMARY KEY,
  session_id                  TEXT NOT NULL,
  name                        TEXT NOT NULL,
  provider_name               TEXT NOT NULL,
  model_id                    TEXT NOT NULL,
  -- The account the binding pins, never the one a switch landed on; NULL follows the provider's
  -- current account.
  provider_account_id         TEXT,
  effort                      TEXT,  -- the reasoning effort; NULL for the driver's default
  options                     TEXT,  -- the session options set, a JSON list of {id, value}
  output_speed                TEXT,  -- the output speed picked; NULL for the provider's default
  larger_window               INTEGER, -- the larger window in tokens; NULL for the model's default
  resolved_configuration      TEXT,  -- the saved definition as resolved at birth, in JSON
  instructions                TEXT AS (json_extract(resolved_configuration, '$.instructions')),
  tool_allowlist              TEXT AS (json_extract(resolved_configuration, '$.toolAllowlist')),
  resolved_from_definition_id TEXT AS
                              (json_extract(resolved_configuration, '$.resolvedFromDefinitionId')),
  ancestry                    TEXT NOT NULL DEFAULT '[]',  -- the chain from lead to parent
  -- NULL, or the JSON of the switch accepted and not applied, with its device and its interrupt's
  -- dispatch.
  pending_switch              TEXT,
  created_at                  TEXT NOT NULL,
  updated_at                  TEXT NOT NULL
) STRICT;

CREATE INDEX idx_agents_session ON agents(session_id);

-- A delivered brief belongs to the session even when its agents are rebuilt from the log.
-- The switch event carries only its byte length. The text stays out of event and search reads.
CREATE TABLE agent_hand_over_briefs (
  session_id TEXT NOT NULL,
  switch_id  TEXT NOT NULL,
  starts_at  INTEGER NOT NULL,
  body       TEXT NOT NULL,
  PRIMARY KEY (session_id, switch_id, starts_at)
) STRICT, WITHOUT ROWID;
";
