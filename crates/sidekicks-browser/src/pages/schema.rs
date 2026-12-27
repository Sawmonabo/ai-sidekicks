//! Visits keep the origin, time and profile responsible for origin storage, never page paths.

use sidekicks_store::database::schema::{SchemaPart, SchemaParts};

/// Preview's session pages and machine-wide origin index.
pub fn schema_parts() -> SchemaParts {
    sidekicks_store::database::schema::schema_parts().with_part(SchemaPart::new(
        "preview",
        "CREATE TABLE preview_pages (
            session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
            frame TEXT NOT NULL CHECK(json_valid(frame))
        ) STRICT;
        CREATE TABLE preview_pending_clears (
            clear_json TEXT UNIQUE NOT NULL CHECK(json_valid(clear_json))
        ) STRICT;
        CREATE TABLE preview_cookie_copies (
            identity TEXT PRIMARY KEY,
            site TEXT NOT NULL,
            expected TEXT,
            verified TEXT
        ) STRICT;
        CREATE TABLE preview_desktop (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            partition_id TEXT NOT NULL
        ) STRICT;
        CREATE TABLE preview_origins (
            origin TEXT PRIMARY KEY,
            visited_at TEXT NOT NULL,
            storage_owner TEXT,
            secondary_writer TEXT,
            desktop_copy INTEGER NOT NULL DEFAULT 0
        ) STRICT;
        CREATE TABLE preview_partitions (
            storage_key TEXT PRIMARY KEY,
            origin TEXT NOT NULL REFERENCES preview_origins(origin) ON DELETE CASCADE
        ) STRICT;",
    ))
}
