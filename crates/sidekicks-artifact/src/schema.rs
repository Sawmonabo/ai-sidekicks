//! The artifact tables of the daemon's one schema, and how many statements the artifact services
//! read them with.
//!
//! A manifest names one artifact and its payload's digest; its payload reference names where the
//! bytes are stored. Several manifests may share one stored payload, so how many references name a
//! storage key is counted from these rows, never kept in a column that could drift from them.

use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_store::database::schema::{SchemaPart, SchemaParts};
use sidekicks_store::database::sql_list::sql_list_of_every;

/// Only daemon-created step payloads can be read or removed through the workflow engine.
pub(crate) fn step_manifest_sql() -> String {
    format!(
        "artifact_type = '{}' AND created_by IS NULL
         AND json_type(metadata, '$.workflowStep') = 'object'",
        <&'static str>::from(ArtifactType::WorkflowOutput)
    )
}

/// A kept value has a dedicated one-item payload, never a client file, plan or saved output.
pub(crate) fn kept_manifest_sql() -> String {
    format!(
        "{} AND run_id IS NULL AND client_idempotency_key IS NULL
         AND workspace_path IS NULL AND plan_id IS NULL AND first_page_of IS NULL
         AND json_extract(metadata, '$.itemCount') IS 1
         AND json_extract(metadata, '$.saved') IS NULL
         AND json_type(metadata, '$.workflowRunId') IS 'text'
         AND json_extract(metadata, '$.workflowRunId')
             IS json_extract(metadata, '$.workflowStep.workflowRunId')",
        step_manifest_sql()
    )
}

/// The statements the artifact services read through the shared read pool: the owner check's two,
/// a client publish's lookup by its key, an attachment's payload read and a manifest's file name,
/// the list's two, a read's five, the chat versions' read of a path's newest hash and their two
/// reads of a chat folder's mount, the payload store's reference count and referenced keys,
/// staging's four reads, a workflow payload's key, a step attachment, saved outputs and the
/// selected original for export.
pub const ARTIFACT_STATEMENT_CAPACITY: usize = 25;

/// The questions' list and the artifact tables' own part.
pub(crate) fn schema_parts() -> SchemaParts {
    sidekicks_session::questions::schema::schema_parts()
        .with_part(SchemaPart::new("artifacts", artifact_schema_sql()))
}

fn artifact_schema_sql() -> String {
    let artifact_types = sql_list_of_every::<ArtifactType>();
    let kept_manifest = kept_manifest_sql();
    format!(
        "
-- A purge detaches workflow values and transfers shared chat versions to a surviving holder.
CREATE TABLE artifact_manifests (
  id                     TEXT PRIMARY KEY,         -- UUIDv7, minted by the daemon
  session_id             TEXT,                     -- NULL only for detached kept values
  run_id                 TEXT,
  -- The device the request that made it came from; NULL for an artifact the daemon produced.
  created_by             TEXT,
  -- A client's publish's own key, so a resent publish answers this manifest; NULL otherwise.
  client_idempotency_key TEXT,
  artifact_type          TEXT NOT NULL CHECK(artifact_type IN ({artifact_types})),
  content_hash           TEXT NOT NULL,            -- the payload's SHA-256, 'sha256:<hex>'
  size_bytes             INTEGER NOT NULL,         -- the payload's length, measured by the daemon
  metadata               TEXT NOT NULL DEFAULT '{{}}', -- JSON: the file name and the media type
  -- A chat's file or folder: its path in the chat folder; NULL for every other artifact.
  workspace_path         TEXT,
  -- The chat folder's managed mount the path lies in, whichever chat holding it wrote the path;
  -- NULL for every other artifact. No foreign key, as on session_id, so the folder's last purge
  -- removes its rows in its own order.
  repo_mount_id          TEXT,
  -- Counts from 1 within (repo_mount_id, workspace_path); 1 for every other artifact.
  version_number         INTEGER NOT NULL DEFAULT 1 CHECK(version_number >= 1),
  plan_id                TEXT,                     -- the plan record whose text this is
  -- A PDF's first page drawn as a picture: the PDF's manifest; NULL for every other artifact.
  first_page_of          TEXT REFERENCES artifact_manifests(id),
  page_count             INTEGER CHECK(page_count >= 1), -- the PDF's, set with first_page_of
  created_at             TEXT NOT NULL,            -- RFC 3339 UTC, ms precision
  CHECK (session_id IS NOT NULL OR ({kept_manifest}) IS TRUE),
  CHECK ((workspace_path IS NULL) = (repo_mount_id IS NULL)),
  CHECK ((first_page_of IS NULL) = (page_count IS NULL))
) STRICT;

-- The outputs saved for the run's result in publication order.
CREATE INDEX idx_artifact_manifests_workflow_output
  ON artifact_manifests(json_extract(metadata, '$.workflowOutput.workflowRunId'), created_at, id)
  WHERE created_by IS NULL AND json_extract(metadata, '$.saved') = 1;
CREATE INDEX idx_artifact_manifests_workflow_step
  ON artifact_manifests(json_extract(metadata, '$.workflowRunId'))
  WHERE created_by IS NULL AND json_type(metadata, '$.workflowStep') = 'object';
CREATE INDEX idx_artifact_manifests_session ON artifact_manifests(session_id);
CREATE INDEX idx_artifact_manifests_run ON artifact_manifests(run_id) WHERE run_id IS NOT NULL;
CREATE INDEX idx_artifact_manifests_hash ON artifact_manifests(content_hash);
-- SQLite treats each NULL as distinct, so only a client's publishes dedupe.
CREATE UNIQUE INDEX idx_artifact_manifests_client_idempotency_key
  ON artifact_manifests(session_id, client_idempotency_key);
-- A chat folder path's versions, and the next version's number counted on a write.
CREATE UNIQUE INDEX idx_artifact_manifests_path_version
  ON artifact_manifests(repo_mount_id, workspace_path, version_number)
  WHERE workspace_path IS NOT NULL;
CREATE INDEX idx_artifact_manifests_plan ON artifact_manifests(plan_id) WHERE plan_id IS NOT NULL;
-- A PDF's one first-page picture.
CREATE UNIQUE INDEX idx_artifact_manifests_first_page_of ON artifact_manifests(first_page_of)
  WHERE first_page_of IS NOT NULL;

-- Where a manifest's payload is stored. Written in the manifest's own transaction, after it.
CREATE TABLE artifact_payload_refs (
  id              TEXT PRIMARY KEY,
  manifest_id     TEXT NOT NULL REFERENCES artifact_manifests(id),
  storage_path    TEXT NOT NULL,                  -- the content store's key
  media_type      TEXT NOT NULL,                  -- read from the payload's bytes
  size_bytes      INTEGER NOT NULL,
  -- A picture's size, read from its header with its EXIF orientation applied; NULL otherwise.
  pixel_width     INTEGER,
  pixel_height    INTEGER,
  created_at      TEXT NOT NULL                   -- RFC 3339 UTC, ms precision
) STRICT;

CREATE INDEX idx_artifact_payload_refs_manifest ON artifact_payload_refs(manifest_id);
-- How many references name a storage key is counted on every reclaim decision.
CREATE INDEX idx_artifact_payload_refs_storage_path ON artifact_payload_refs(storage_path);
"
    )
}
