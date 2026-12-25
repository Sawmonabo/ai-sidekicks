//! The budget table of the daemon's one schema: one row per session holding its two limits.
//!
//! The row is the daemon's own truth, written when a limit is set and read back as written; it is
//! no projection of the event log, so a rebuild leaves it alone.

use sidekicks_store::database::schema::{SchemaPart, SchemaParts};

/// The runs' list and the budget table's own part.
pub fn schema_parts() -> SchemaParts {
    crate::run::schema::schema_parts().with_part(SchemaPart::new("session_budgets", BUDGET_SQL))
}

const BUDGET_SQL: &str = "
-- A new session copies the current defaults, including Unlimited.
CREATE TABLE session_budgets (
  session_id              TEXT PRIMARY KEY,
  spend_limit_usd_micros  INTEGER,  -- whole micro-dollars across every provider; NULL unlimited
  tokens_per_run          INTEGER,  -- input and output tokens together for one run; NULL unlimited
  spend_held              INTEGER NOT NULL DEFAULT 0 CHECK(spend_held IN (0,1)),
  spend_released_by       TEXT, -- device to continue an interrupt still in flight at release
  tokens_raised_by        TEXT,
  tokens_changed_through  INTEGER,  -- run admissions at or before this sequence take the new limit
  updated_at              TEXT NOT NULL,
  CHECK(spend_limit_usd_micros IS NULL OR spend_limit_usd_micros >= 0),
  CHECK(tokens_per_run IS NULL OR tokens_per_run >= 1)
) STRICT;

-- One duration and the price at the end of each call, including a plan account's list value.
CREATE TABLE session_voice_calls (
  call_id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  provider_name TEXT NOT NULL,
  account_id TEXT NOT NULL,
  model TEXT, -- NULL when the provider could not identify the model
  after_sequence INTEGER NOT NULL, -- position among the session's other charges
  elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms >= 0),
  usd_micros INTEGER CHECK(usd_micros IS NULL OR usd_micros >= 0)
) STRICT;
CREATE INDEX idx_session_voice_calls ON session_voice_calls(session_id);
CREATE INDEX idx_unpriced_voice_calls ON session_voice_calls(call_id)
  WHERE usd_micros IS NULL AND model IS NOT NULL;
CREATE INDEX idx_session_voice_notices ON session_events(session_id, sequence DESC)
  WHERE type='session.notice.posted' AND CASE WHEN json_valid(payload) THEN
  json_extract(payload, '$.kind') IN ('voiceStarted','voiceEnded') END;
";
