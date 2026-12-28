# Artifact Tables (Plan-011)

The artifact tables belong to the daemon's [Local SQLite Schema](local-sqlite-schema.md). Each producer writes the [manifest](../contracts/api-payload-contracts.md) and its payload reference in one transaction. The required digest and size come from the stored bytes. File names live in `metadata`.

Each `(repo_mount_id, workspace_path)` has one sequence of versions across all chats holding the managed folder. Each verified file tool write gets a distinct manifest, even when the manifests share one stored payload. A watch report advances the sequence only for a new path, changed bytes or a switch between file and folder. A folder uses `inode/directory` and the empty payload.

Purging a session transfers its versions in a shared chat folder to the earliest surviving holder by updating `session_id`. The manifest ids, version numbers, timestamps and payload references stay intact. Purging the last holder removes the folder's versions.

A plan has one manifest per proposal with its `plan_id` set. The list reads its state from the [plan record](local-sqlite-schema.md#approval-tables-plan-009). A new session's seed plan has its own manifest over the same bytes.

A PDF preview has its own PNG payload and manifest. The daemon commits both pairs together and publishes one event for the PDF. A preview belongs to the same session as its PDF and follows that version through copying, rehoming and deletion. Exports and attachment resolution exclude generated pages. Each payload is reclaimed only when its last reference is gone. If drawing fails the PDF keeps its original bytes and has no preview row.

When a session is purged, each large value a workflow still keeps retains its own manifest and payload reference. The purge removes the session ID after matching the manifest and producing run to the kept value. Only the workflow engine can read this detached payload. Replacing or clearing the value or deleting the workflow releases it.

```sql
-- Owner: Plan-011
CREATE TABLE artifact_manifests (
  id                 TEXT PRIMARY KEY,             -- UUIDv7, minted by the daemon
  session_id         TEXT,                         -- NULL only for detached kept values
  run_id             TEXT,
  -- The device the request that made it came from; NULL for an artifact the daemon produced.
  created_by         TEXT,
  -- A client's publish's own key, so a resent publish answers this manifest; NULL otherwise.
  client_idempotency_key TEXT,
  artifact_type      TEXT NOT NULL
                     CHECK(artifact_type IN ('file', 'diff', 'summary', 'log', 'design',
                                             'workflowOutput')),
  content_hash       TEXT NOT NULL,                -- the payload's SHA-256, 'sha256:<hex>'
  size_bytes         INTEGER NOT NULL,             -- the payload's length, measured by the daemon
  metadata           TEXT NOT NULL DEFAULT '{}',   -- JSON: the file name and the media type
  -- A chat's file or folder: its path in the chat folder; NULL for every other artifact.
  workspace_path     TEXT,
  -- The chat folder's managed mount the path lies in, whichever chat holding it wrote the path;
  -- NULL for every other artifact. No foreign key, as on session_id, so the folder's last purge
  -- removes its rows in its own order.
  repo_mount_id      TEXT,
  -- Counts from 1 within (repo_mount_id, workspace_path); 1 for every other artifact.
  version_number     INTEGER NOT NULL DEFAULT 1 CHECK(version_number >= 1),
  plan_id            TEXT,                         -- the plan record whose text this is; NULL otherwise
  -- A PDF's first page drawn as a picture: the PDF's manifest; NULL for every other artifact.
  first_page_of      TEXT REFERENCES artifact_manifests(id),
  page_count         INTEGER CHECK(page_count >= 1), -- the PDF's, set with first_page_of
  created_at         TEXT NOT NULL,                -- RFC 3339 UTC, ms precision
  CHECK (session_id IS NOT NULL OR (
    artifact_type = 'workflowOutput' AND created_by IS NULL
    AND json_type(metadata, '$.workflowStep') = 'object'
    AND run_id IS NULL AND client_idempotency_key IS NULL
    AND workspace_path IS NULL AND plan_id IS NULL AND first_page_of IS NULL
    AND json_extract(metadata, '$.itemCount') IS 1
    AND json_extract(metadata, '$.saved') IS NULL
    AND json_type(metadata, '$.workflowRunId') IS 'text'
    AND json_extract(metadata, '$.workflowRunId')
        IS json_extract(metadata, '$.workflowStep.workflowRunId')
  ) IS TRUE),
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

-- Owner: Plan-011
-- Where a manifest's payload is stored. Written in the manifest's own transaction, after it.
CREATE TABLE artifact_payload_refs (
  id              TEXT PRIMARY KEY,
  manifest_id     TEXT NOT NULL REFERENCES artifact_manifests(id),
  storage_path    TEXT NOT NULL,                  -- the content store's key
  media_type      TEXT NOT NULL,                  -- read from the payload's bytes
  size_bytes      INTEGER NOT NULL,
  pixel_width     INTEGER,                        -- read from a picture's header at ingest, EXIF
  pixel_height    INTEGER,                        -- orientation applied; NULL unless the bytes are a picture
  created_at      TEXT NOT NULL                   -- RFC 3339 UTC, ms precision
) STRICT;

CREATE INDEX idx_artifact_payload_refs_manifest ON artifact_payload_refs(manifest_id);
-- How many references name a storage key is counted on every reclaim decision.
CREATE INDEX idx_artifact_payload_refs_storage_path ON artifact_payload_refs(storage_path);
```
