//! The timed fires a provider keeps for each session, its one-shot wake-ups and jobs and its
//! recurring jobs, kept so the daemon's next start queues the resume of a sleeping session that
//! keeps a live recurring job, brought up a few at a time, and wakes another for its one-shot fire
//! ahead.

/// The kept schedules' table, keyed by the session and each schedule's place in its list.
pub(super) const SESSION_KEPT_SCHEDULES_SCHEMA_SQL: &str = "
-- ---------------------------------------------------------------------------
-- Kept schedules: each session's timed fires as its provider last reported
-- them, replaced whole at each change, read at the daemon's start to queue
-- the resume of a sleeping session with a live recurring job and to wake
-- another for its one-shot fire ahead.
-- ---------------------------------------------------------------------------
CREATE TABLE session_kept_schedules (
  session_id    TEXT NOT NULL,
  position      INTEGER NOT NULL CHECK (position >= 0),
  job_id        TEXT,          -- the provider's id for the job, where it named one
  fires_at      TEXT,          -- a one-shot fire's instant, RFC 3339 UTC, ms precision
  cron          TEXT,          -- a recurring job's five-field schedule, in local time
  next_fire_at  TEXT,          -- the recurring job's next run, where the provider said
  expires_at    TEXT,          -- when the recurring job expires, where the provider said
  CHECK ((fires_at IS NULL) <> (cron IS NULL)),
  CHECK (cron IS NOT NULL OR next_fire_at IS NULL),
  CHECK (cron IS NOT NULL OR expires_at IS NULL),
  PRIMARY KEY (session_id, position)
) STRICT;
";
