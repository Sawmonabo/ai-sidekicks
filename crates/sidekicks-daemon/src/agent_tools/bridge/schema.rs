//! The bridge's part of the daemon's schema: one row per handle an `agent_run` answered, kept
//! until its session is purged.

use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::sql_list::sql_list_of_every;

use super::handles::BridgeHandleCloseReason;

/// The bridge's handles' part of the daemon's schema.
pub(crate) fn schema_part() -> SchemaPart {
    SchemaPart::new(
        "agent_bridge_handles",
        format!(
            "
-- ---------------------------------------------------------------------------
-- agent_bridge_handles: one row per handle an agent's agent_run answered, numbered from 1 within
-- its session in the order minted. The agents a row names are kept by value: the agents' list is
-- rebuilt from the log, which deletes its rows, and a handle outlives that rebuild.
-- ---------------------------------------------------------------------------
CREATE TABLE agent_bridge_handles (
  session_id        TEXT NOT NULL,
  number            INTEGER NOT NULL CHECK(number >= 1),
  -- The agent the handle reaches; that agent's newest run is the handle's run.
  bridged_agent_id  TEXT NOT NULL,
  caller_agent_id   TEXT NOT NULL,  -- the agent whose agent_run minted it
  opened_at         TEXT NOT NULL,
  reported_sequence INTEGER NOT NULL DEFAULT -1,
  closed_at         TEXT,           -- NULL while the handle is open
  close_reason      TEXT CHECK(close_reason IN ({close_reasons})),
  CHECK((closed_at IS NULL) = (close_reason IS NULL)),
  PRIMARY KEY (session_id, number)
) STRICT;
",
            close_reasons = sql_list_of_every::<BridgeHandleCloseReason>()
        ),
    )
}
