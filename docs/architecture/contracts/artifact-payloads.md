# Artifact Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-011 — Artifacts Files And Attachments

```ts
// ArtifactPublish and ArtifactRead return the manifest defined in
// crates/sidekicks-contracts/src/artifacts/. Its id, stored content and write time stay
// fixed. The list and read facts describe the version and its place in the file history.
// A session purge can transfer a shared file's ownership to another holder.

// artifactType discriminator (Spec-012 §Interfaces And Contracts) — the five Spec-012 §Required
// Behavior families (file, diff, summary, log, design) plus workflowOutput, the Spec-015 §Output
// Mode Specification workflow phase-output type. Spec-012 §Required Behavior admits "at least"
// those families, so workflow_output adds to them (D-011-3).
type ArtifactType = "file" | "diff" | "summary" | "log" | "design" | "workflowOutput";

interface ArtifactManifest {
  id: ArtifactId;
  sessionId: SessionId; // current owner, which can differ from the viewing session
  runId?: RunId;
  createdBy?: string; // = SQLite `created_by` — the device the publishing request came from; absent when the daemon itself produced the artifact
  artifactType: ArtifactType; // discriminator — Spec-012 §Interfaces And Contracts (D-011-3: file|diff|summary|log|design|workflow_output)
  digest: string; // OCI `digest` (SHA-256) = SQLite content_hash — required: a content-addressed manifest always has one (I-011-1)
  size: number; // OCI manifest-descriptor `size` (payload byte length) = SQLite size_bytes — server-derived, always present
  // daemon-side provenance, the file name and the media type (Spec-012)
  metadata: Record<string, unknown>;
  createdAt: string;
}

// ArtifactPublish — Spec-012 §Interfaces And Contracts: "must return artifact id and manifest
// metadata." Trust-boundary rule (Spec-012 §Ingest Validation And Payload Bounds (V1)): the ingest
// pipeline binds to the TRUST BOUNDARY, not to a method name. A publish arriving from across the
// local client↔daemon boundary runs the same validation pipeline over `payload`, and one declaring
// `artifactType: "file"` is refused outright and directed to ArtifactIngest — the file family
// reaches the manifest space only through the validated ingest path. Daemon- and engine-produced
// publishes (the common case for the other families) originate inside the boundary and are not
// re-validated.
interface ArtifactPublishRequest {
  sessionId: SessionId;
  runId?: RunId;
  artifactType: ArtifactType; // discriminator — see ArtifactManifest.artifactType (Spec-012 §Interfaces And Contracts; D-011-3)
  payload: Uint8Array; // the artifact bytes, a `Bytes` attachment beside the JSON in the frame codec, bounded by the frame's 4 MiB attachment cap. The daemon hashes the bytes as sent: content_hash and size_bytes bind them, so two publishes of identical content share one CAS entry. A boundary-crossing publish is single-call; larger file bytes take the ArtifactIngest trio, and daemon-internal publishes never cross the wire (Spec-012 §Ingest Validation And Payload Bounds (V1))
  clientIdempotencyKey: string; // a UUID, kept on the manifest's row: a resend under the same key after a reconnect answers the first publish's manifest, never a second; the same key in the same session with a different run, type or payload is refused artifact.idempotencyConflict (422)
  mediaType: string; // MIME type
  // `size`/`digest` are not here: the daemon derives size_bytes + content_hash from `payload`
  // (D-011-2).
  metadata?: Record<string, unknown>;
}
interface ArtifactPublishResponse {
  manifest: ArtifactManifest; // embedded manifest metadata (Spec-012 §Interfaces And Contracts); manifest.id is the artifact id, manifest.digest the content hash — no resolvable-URL indirection (D-011-2)
}

// To open a chat file, any version's id identifies its managed mount and path.
// The read resolves a version within that group. Other artifacts have only version 1.
// The viewer uses the picture dimensions and PDF preview facts before loading the original.
interface ArtifactReadRequest {
  artifactId: ArtifactId;
  version?: number; // oldest is 1, omitted for the newest when opening a file
  // A download supplies the viewing session on every read. It must also supply
  // the displayed manifest.id and versionNumber as artifactId and version.
  exportSessionId?: SessionId;
  // How much of the payload the read returns, one member so a window cannot sit beside a read that
  // declines the bytes:
  // - none: the handle only.
  // - whole: the bytes when they fit in one message, the handle otherwise.
  // - range: one window, `length` bytes from `offset` (counted from 0), at most ARTIFACT_CHUNK_MAX_BYTES
  //   so its bytes fit one message's attachment cap; a window reaching past the end answers the bytes up to the
  //   end. A payload too large for one message is read whole by asking for its windows in turn, so a
  //   text body, a picture or a PDF is never cut short.
  payloadSelection:
    | { kind: "none" }
    | { kind: "whole" }
    | { kind: "range"; offset: number; length: number };
}
// Two arms, never three independent optional members, because only these two replies can be acted on:
// a handle to fetch the bytes with, or the bytes. A read that did not ask for the
// payload lands on the handle arm, and so does one that asked but whose payload would not fit in
// one message's attachment cap: a served answer, not a refusal.
type ArtifactReadResponse =
  | (ArtifactReadFacts & { payloadHandle: string }) // CAS key or URL for deferred retrieval
  | (ArtifactReadFacts & {
      payloadHandle?: string; // allowed beside the bytes
      payload: Uint8Array; // a `Bytes` attachment: the whole payload, or the window a `range` selection asked for, as raw bytes
    });
interface ArtifactReadFacts {
  manifest: ArtifactManifest; // the version in view's own manifest, the same envelope ArtifactPublish embeds (Spec-012 §Interfaces And Contracts); its createdAt is when that version was written
  workspacePath?: string; // relative to the managed chat folder
  versionNumber: number; // the version in view, counted from 1 and never above versionCount
  versionCount: number; // how many versions exist, which the file pane's stepper reads
  naturalSize?: { width: number; height: number }; // a picture only, in pixels, read from its header at ingest with its EXIF orientation applied, so it is the size the picture is drawn at
  pdfPreview?: { firstPageArtifactId: ArtifactId; pageCount: number }; // a PDF whose first page could be generated
}

// ArtifactList — the session's artifacts: every plan the agent finished and, on a chat session, every
// file and folder of the chat folder it holds, whichever holder wrote them, each listed once; a file
// entry's `manifest.sessionId` names the current owner of that version, which can differ from the
// session asked about. The inspector's `Artifacts` section and a chat's
// files-written row both read it, and the section's count is the number of entries listed. A plan's
// state word is its plan record's (the `plans` projection, moved only by the `plan.*` events), joined by
// the manifest's plan id; a hand-off's seed plan, written again in the fresh session, lists there as
// `accepted`.
interface ArtifactListRequest {
  sessionId: SessionId;
}
type ArtifactListEntry =
  | {
      kind: "plan";
      manifest: ArtifactManifest;
      planId: PlanId;
      title: string; // the plan's first heading
      state: PlanState; // waiting | accepted | handedOff | open
    }
  | {
      kind: "file";
      manifest: ArtifactManifest; // the newest version's; a folder's media type is `inode/directory`
      path: string; // the file's or folder's path in the chat's managed workspace
      versionCount: number; // versions of this path, including changes between file and folder
    };
interface ArtifactListResponse {
  artifacts: ArtifactListEntry[];
}

// The native save dialog grants a destination for the selected original.
interface ArtifactExportRequest {
  sessionId: SessionId; // the viewing session, which can hold a shared chat folder
  artifactId: ArtifactId; // the selected original's manifest.id, including for a PDF
  filePath: string; // main replaces a single-use save-dialog grant bound to both IDs
}
interface ArtifactExportResponse {
  artifactId: ArtifactId;
}

// ArtifactIngest — the interface family purpose-built for untrusted caller-supplied bytes, and
// the primary surface the Spec-012 §Ingest Validation And Payload Bounds (V1) pipeline binds (the
// pipeline binds to the trust boundary, not to a method name — see the ArtifactPublish note above
// for the boundary-crossing publish arm). The other artifactType families are daemon- or
// engine-produced in the common case and carry no untrusted-upload surface. Ingest is a THREE-CALL
// STREAM, not a single payload-bearing call (Spec-012 §Ingest Validation And Payload Bounds (V1),
// transport binding): the frame codec caps each message's JSON at MAX_MESSAGE_BYTES and its
// attachments at 4 MiB, each checked from its declared length BEFORE the bytes are buffered
// (declared in crates/sidekicks-contracts/src/jsonrpc/message.rs and enforced by
// crates/sidekicks-daemon/src/ipc/local_gateway.rs, Spec-006 §Wire Format), so a payload larger
// than one message cannot cross it and a single-call shape would be un-implementable on this wire.
// Chunks spool to a daemon-held temporary file OUTSIDE the CAS until Complete; the byte bound binds
// three times — the message's attachment cap, Start's declared total, and the spooled running count
// at every Write, whose first breach terminates the stream and deletes the spool. An abandoned
// stream's spool is reaped by a daemon-local mtime-clocked reaper 48 h after its last write. The
// stream is a PROTOCOL, not a loose call sequence (Spec-012 stream protocol): Start, like a
// boundary-crossing publish once its frame is read, is refused
// artifact.ingest.capacityExhausted (429 — transient, retry later, no stream state created) at
// max_active_ingest_streams open uploads, streams and publishes counted together, or when the
// spool's volume, its free space read at admission, has no room for the declaration beside the open
// uploads' reservations; sequencing is retry-idempotent with violations terminal
// (artifact.ingest.streamInvalid, 409 — restart from Start); and a stream's tenure is wall-clock-
// bounded by max_ingest_stream_lifetime from Start, because the mtime reaper cannot see a hostile
// trickle that keeps its spool young. `mediaType` and `declaredSizeBytes` are ADVISORY INPUT, never
// trusted facts: the daemon derives both from the spooled bytes at Complete and reconciles — with
// per-field consequences that are deliberately NOT the same. A declared TYPE never refuses
// anything: the type read from the bytes is recorded and the declaration is dropped (Spec-012
// pipeline step 1), with one use of it. Bytes whose signature names no type and that are valid
// UTF-8 are recorded as the declared type when it is a text type (`text/*`, `application/json` or
// `image/svg+xml`), and as `text/plain` when it is not or none was declared; any other bytes naming
// no type are recorded `application/octet-stream`. A smaller actual SIZE resolves to the derived
// value in the response — but the declaration is also the stream's spool RESERVATION and per-stream
// ceiling: the running count exceeding it refuses artifact.tooLarge (413) and deletes the spool,
// because admission against the disk's room counts declared bytes and an unenforced declaration
// would make it gameable. The derived values are what reach the manifest, the CAS key, and every
// downstream consumer. EVERY call of the trio is retry-safe against a lost response, and only
// Start's `clientIdempotencyKey` carries idempotency state: a retried Start answers the first
// `ingestId`, a retried Write is acknowledged without re-appending, and a retried Complete returns
// the saved result, its original response verbatim, from a completion record the daemon holds on
// the stream's own registry entry. Calls on one ingestId are additionally SINGLE-FLIGHT — sequence
// validation, spool append, running-count and digest advance, and acknowledgment run as one
// critical section per stream — so an original racing its own retry takes the retry path rather
// than double-appending; concurrent calls on DIFFERENT streams never contend. Admission is likewise
// a serialized reserve-then-install ledger over the open-upload count and the reservation total
// against the disk's free space, so two concurrent Starts cannot both pass one remaining slot's
// bound. The trio's request shapes live in `crates/sidekicks-contracts/src/artifacts/`, beside
// `ArtifactListRequest` and `ArtifactReadRequest`. The trio has no abort call: Spec-012 names none,
// and an abandoned stream's spool is reaped as above.
interface ArtifactIngestStartRequest {
  sessionId: SessionId;
  runId?: RunId;
  fileName: string; // caller-supplied; before it is recorded it is normalized — its last segment that is not blank, its control and format characters dropped, in Unicode NFC, trimmed and cut to FILE_PATH_MAX_LEN code points, `attachment` where nothing is left — and it is NEVER a storage path component — CAS addressing keys the payload by its SHA-256 (Spec-012 §Implementation Notes)
  mediaType?: string; // ADVISORY and OPTIONAL — absent is a first-class state; the type read from the bytes is what the manifest records, a declared text type kept only for UTF-8 bytes that name no type, and no declaration refuses anything (Spec-012 pipeline step 1)
  declaredSizeBytes: number; // ADVISORY as metadata, BINDING as a reservation: reserved against the spool volume's free space, read at admission (a declaration the free disk cannot hold even with no other stream open is refused artifact.tooLarge (413) up front, naming the file and the room the disk has, since waiting can never admit it), and enforced as the stream's per-stream spool ceiling — the running count may not exceed it; a smaller actual size reconciles downward at Complete without refusal
  clientIdempotencyKey: string; // UUID scoped to session and authenticated caller for the stream's lifetime. A resend after reconnect returns the same stream. A different run, file name or declared size under that key is refused artifact.idempotencyConflict (422).
}
interface ArtifactIngestStartResponse {
  // Only the opening caller can write or complete. For browser draft files session.attachment.add
  // takes the fully written stream instead of a separate Complete (see session-payloads.md).
  ingestId: string; // opaque single-use stream handle, session-bound and wall-clock-bounded by max_ingest_stream_lifetime from Start; scopes every subsequent Write/Complete call — each refused artifact.ingest.streamInvalid (409) once the stream is terminated, expired, or unknown, and every Write once it is completed. ONE carved exception: a retried Complete on a completed stream whose completion record still lives returns the saved result, the original response verbatim — see ArtifactIngestCompleteRequest
}
interface ArtifactIngestWriteRequest {
  ingestId: string;
  sequenceNumber: number; // 0-based, strictly consecutive. The daemon retains the last acknowledged sequence + the last appended chunk's SHA-256: an exact retry — same sequence, same bytes, the ordinary retry after a lost Write response — is acknowledged idempotently WITHOUT re-appending, so client retries are always safe; a same-sequence chunk with different bytes, a gap, or a regression terminates the stream (spool deleted) and refuses artifact.ingest.streamInvalid (409) — restart from Start
  chunk: Uint8Array; // a `Bytes<1, 524288>` attachment beside the JSON: at most max_attachment_chunk_bytes = 512 KiB of payload (Spec-012 §Bounds), raw bytes that every byte bound counts as sent
}
interface ArtifactIngestWriteResponse {
  ingestId: string;
  receivedBytes: number; // spooled running total of bytes after this chunk — the enforced byte bound; exceeding the Start-declared total refuses with artifact.tooLarge (413) and deletes the spool
}
interface ArtifactIngestCompleteRequest {
  ingestId: string; // the request's ONLY member — Complete runs the pipeline over the spooled bytes (type detection reads a bounded leading prefix); step 3's admitting CAS rename commits the payload — admission is the pipeline's final successful act (Spec-012 pipeline step 3). IDEMPOTENT within the stream's lifetime: the response is recorded on the stream's registry entry, stamped with the committed digest, so a retry after a lost response returns that saved response VERBATIM — same artifactId, same contentHash — re-running no gate and inserting no second manifest row. Because this request carries no member beyond the ingestId, a "divergent" Complete has no wire form; the digest stamp is a fail-closed defense-in-depth check against a state a daemon-minted single-use handle makes unreachable, not a caller-supplied discriminator. The record is held in memory for the entry's lifetime, at most 64 records at once with the oldest let go first, so past max_ingest_stream_lifetime or that bound the retry receives artifact.ingest.streamInvalid (409) and a re-ingest costs a second manifest row over one deduplicated CAS payload, never duplicated bytes
}
interface ArtifactIngestCompleteResponse {
  artifactId: ArtifactId;
  contentHash: string;
  normalizedName: string;
  derivedMediaType: string; // read from the payload's bytes, or, for UTF-8 bytes naming no type, the declared text type — this is what the manifest records; returned so a caller that guessed wrong learns the reconciled truth
  derivedSizeBytes: number; // server-derived byte length of the spooled payload — likewise authoritative over Start's declared bound
}

// --- Attachment references on turn-scoped carriers (Spec-012 §Interfaces And Contracts).
//     The element type is ArtifactId — an id into Spec-012's manifest space — carried as an ordered
//     ArtifactId[], never an untyped element and never an inline byte payload: a carrier references
//     artifacts by id only, and caller bytes enter through the boundary-validated ingest paths — the
//     ArtifactIngest trio, or a boundary-crossing ArtifactPublish payload, both of which run the
//     Spec-012 validation pipeline before anything is admitted. Caller-declared order
//     is preserved end to end, and an element the turn cannot resolve or deliver surfaces as an explicit
//     unresolved marker in its declared position naming its cause, `deleted` — silently dropping it
//     is prohibited (Spec-012 §Fallback Behavior). A carrier holds as many attachments as the daemon
//     and the provider accept, with no count of the app's own.
//     The two carriers are typed `ArtifactId[]` by the plans that own them, never from the Plan-011
//     side (CP-011-1): Plan-003 types the driver boundary's SteerPayload.attachments
//     (provider-driver-payloads.md §Plan-003, where the carrier contract is stated once), and Plan-002
//     types `agent.queueItem.create`'s attachments, the message's `attachments` on
// AgentQueueItemCreateRequest (run-control-payloads.md §Plan-002), which is how a person's steer
//     carries its files; no
//     intervention carries attachments. So every V1 attachment carrier is typed, and no V1 carrier is
//     wired to deliver an attachment over an untyped arm. ---
```

> **The artifact manifest envelope.** The ArtifactPublish/ArtifactRead pair composes a single named `ArtifactManifest` envelope ([Spec-012 §Interfaces And Contracts](../../specs/012-artifacts-files-and-attachments.md#interfaces-and-contracts)) instead of inlining and duplicating the fields — this is the `ArtifactManifest` shape Plan-011 Task 1 mints. `ArtifactPublishResponse` embeds `manifest: ArtifactManifest` per [Spec-012 §Interfaces And Contracts](../../specs/012-artifacts-files-and-attachments.md#interfaces-and-contracts) ("must return artifact id **and manifest metadata**"): the `ArtifactRead` clause grants handle/inline latitude to the **payload** on _Read_ only, never to the manifest, so both responses return the manifest metadata inline (D-011-2). `ArtifactReadResponse` is `manifest` + `payloadHandle?`/`payload?` ([Spec-012 §Interfaces And Contracts](../../specs/012-artifacts-files-and-attachments.md#interfaces-and-contracts)). The wire envelope mirrors the `artifact_manifests` row in [Local SQLite Schema](../schemas/local-sqlite-schema.md) 1:1: `digest`/`size` are **required** on the wire because a content-addressed manifest always carries both (I-011-1), and the at-rest `content_hash`/`size_bytes` columns are correspondingly **`NOT NULL`** — each producer (ArtifactIngest, ArtifactPublish) computes the SHA-256 + byte length from its own payload and inserts its manifest with both columns set in the same transaction as the payload-ref, and ArtifactIngest and ArtifactPublish are independent producers (the `artifactId` `ArtifactIngestCompleteResponse` returns resolves from the ingest-written manifest, not a later publish), so there is no payload-less manifest to reconcile (D-011-1). Producer inputs are closed too (D-011-2): `size`/`digest` stay server-derived from `payload`, and the file name rides in `metadata`. The stored bytes, digest and size stay fixed if a purge reassigns a shared version to another session.

**Plan artifacts and a chat's files.** Two console surfaces are projections of this manifest space and add no store of their own. **A finished plan** is written by the daemon as an artifact of its session in the existing summary family the moment the plan turn ends, keyed by its own stable id and carrying the plan's text as the agent wrote it; its manifest is written once and never changed; the plan's word — waiting, accepted, handed on, open — is the plan record's, which the list joins by the manifest's plan id, and a fresh session lists its seed plan, written there over the same bytes, as accepted; the plan reader renders the STORED text and never the provider's own plan file. The artifact survives a restart and is listed on the person's other devices, which is the whole reason the plan is an artifact rather than a rendering of a held request.

**A chat session's files** share a version history across sessions that hold the same managed mount. Each path has its own sequence of manifests numbered from 1. Each verified file tool write adds a manifest, even for identical bytes. A watch report adds a manifest only for a new path, changed bytes or a switch between file and folder. After downtime the service can capture only the final state of each path. Earlier versions remain available for the file pane to show and compare with their predecessors. Chat comparisons use only these saved versions. A folder manifest has media type `inode/directory` and an empty payload.

**Saving a copy.** A linked device calls `artifact.read` with `exportSessionId`. The service checks that the viewing session owns the selected original or holds its chat folder. An omitted version, an id that only names another version of the group, or loss of access returns `artifact.notFound`. Folders, generated PDF page images and staged pictures still open to covering cannot be exported. A PDF saves as the full original.

The client checks the displayed manifest id, owner, digest, size and version on every range, starting at offset zero. Each range must contain the requested bytes up to the end, including an empty byte array for an empty file. After writing the last bytes, the client checks access and manifest identity again with `payloadSelection: { kind: "none" }` before starting the download. A later write can increase `versionCount` without changing the selection. A change of owner during a download stops it.

A client publishes into this manifest space, and the session screen reads it, through these methods on the daemon JSON-RPC transport. `artifact.list` is read again on `artifact.published` rather than on a timer.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `artifact.publish` | `mutation` | `ArtifactPublishRequest` | `ArtifactPublishResponse` |
| `artifact.list` | `query` | `ArtifactListRequest` | `ArtifactListResponse` |
| `artifact.read` | `query` | `ArtifactReadRequest` | `ArtifactReadResponse` |
| `artifact.export` | `mutation` | `ArtifactExportRequest` | `ArtifactExportResponse` |
| `artifact.ingest.start` | `mutation` | `ArtifactIngestStartRequest` | `ArtifactIngestStartResponse` |
| `artifact.ingest.write` | `mutation` | `ArtifactIngestWriteRequest` | `ArtifactIngestWriteResponse` |
| `artifact.ingest.complete` | `mutation` | `ArtifactIngestCompleteRequest` | `ArtifactIngestCompleteResponse` |
