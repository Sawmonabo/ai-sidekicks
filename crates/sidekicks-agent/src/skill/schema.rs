//! Skills are machine settings. Neither their records nor the pending file writes are events.

use sidekicks_store::database::schema::{SchemaPart, SchemaParts};

/// The two reads kept on each database connection, one per table.
pub const STATEMENT_CAPACITY: usize = 2;

/// The library's records and its journal of pending file operations.
pub fn schema_parts() -> SchemaParts {
    SchemaParts::default().with_part(SchemaPart::new("skill_records", SCHEMA))
}

const SCHEMA: &str = "
CREATE TABLE skill_records (
  id                  TEXT NOT NULL PRIMARY KEY,
  origin_provider     TEXT,
  project_id          TEXT,
  place               TEXT,
  source_path         TEXT NOT NULL,
  orphaned            INTEGER NOT NULL CHECK(orphaned IN (0, 1)),
  availability        TEXT NOT NULL CHECK(json_valid(availability)),
  icon                TEXT,
  create_key          TEXT UNIQUE,
  create_request_hash TEXT,
  last_update         TEXT,
  CHECK((create_key IS NULL) = (create_request_hash IS NULL))
) STRICT;
CREATE UNIQUE INDEX skill_folder ON skill_records(coalesce(place, ''), source_path);

CREATE TABLE library_writes (
  kind TEXT NOT NULL CHECK(kind IN ('skill', 'definition')),
  id TEXT NOT NULL PRIMARY KEY,
  place TEXT,
  operation TEXT NOT NULL CHECK(json_valid(operation)),
  committed INTEGER NOT NULL DEFAULT 0 CHECK(committed IN (0, 1))
) STRICT;";
