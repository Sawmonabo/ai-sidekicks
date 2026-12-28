# Data Architecture

## Purpose

Define the system's durable storage model and the boundary between local runtime state and shared control-plane state.

## Scope

This document covers durable stores, event logs, projections, artifacts, and recovery metadata.

## Context

The product requires durable rebuild and recovery while keeping local execution private and machine-scoped. That requires a deliberate split between local runtime storage and shared control-plane storage.

## Responsibilities

- persist runtime events, receipts, projections, and recovery handles locally
- persist the device registry, the signed statement chain and each machine's registration in shared storage; the control plane keeps no session record
- support projection rebuild
- preserve artifact provenance and audit history

## Component Boundaries

| Store | Responsibility |
| --- | --- |
| `Local SQLite Store` | Canonical machine-local event log, command receipts, runtime bindings, queue state, run projections, and approval records needed for local recovery. V1 driver pin: `rusqlite` **0.40.2** with `bundled` (per [ADR-021](../decisions/021-v1-toolchain-selection.md) and [Spec-013 §Driver Pin](../specs/013-persistence-and-recovery.md#driver-pin)) — writes go through one writer thread that owns the write connection, fed by a bounded channel, on `rusqlite` (bundled SQLite) (see [Spec-013 §Writer Concurrency](../specs/013-persistence-and-recovery.md#writer-concurrency)). |
| `Hosted Account Store` | The account and its sign-in state, the device registry, the signed statement chain and each machine's registration, in SQLite inside the relay: the account object's own Durable Object storage on the Workers relay, a SQLite file on the Compose relay ([Deployment Topology §Account Storage](./deployment-topology.md#account-storage), [Hosted Account Schema](./schemas/hosted-account-schema.md)). No session record: a machine's service is its sessions' one store. |
| `Artifact Storage` | Durable artifact payloads and manifests, held on the machine that runs the session. |
| `Projection Layer` | Read-optimized materializations derived from canonical event streams and shared coordination records. |

Artifact Storage uses an OCI-inspired manifest envelope with content-addressable storage (CAS) keyed by SHA-256 for deduplication. Artifacts are stored on the filesystem of the machine that runs the session, and the person's other devices list and read them through Remote Control. The control plane holds no artifact bytes, keys or copies.

Liveness data is ephemeral. A device or a machine is reachable while its relay connection is live, and the control plane records that connection; nothing about liveness is canonical, and nothing is rebuilt from it. There is no shared presence CRDT — liveness answers only which of the user's own endpoints are currently reachable.

## Data Flow

1. Local execution state changes append to the local event log.
2. Local projections update from those events for fast reads and rebuild safety.
3. Device registration, liveness, and relay coordination write to the shared relational store.
4. Artifact manifests record provenance; payloads stay on the machine that runs the session.
5. Clients read merged projections from local and shared stores.

## Event-Sourcing Scope

Governed by [ADR-016: Shared Event-Sourcing Scope](../decisions/016-shared-event-sourcing-scope.md).

V1 scopes event-sourcing to per-machine local event logs. The current execution owner holds the session's authoritative `session_events` table in its Local SQLite (Plan-001 owner; see [local-sqlite-schema.md](./schemas/local-sqlite-schema.md)). There is no shared session event log in the hosted account's database; [the Hosted Account Schema](./schemas/hosted-account-schema.md) holds coordination records only.

**Cross-device event delivery.** Another device reads a session, live and in its history, over its own sealed channel to the owning machine ([ADR-010](../decisions/010-tokens-passkeys-and-the-remote-channel.md)); the relay carries those frames without reading them. Opening a session never replicates its log.

**Explicit transfers.** [Move or copy](../specs/027-remote-control.md#moving-or-copying-a-session) carries a verified history between the two daemons. An inert capture or retained prefix cannot admit work. Move hands off the authoritative session. Copy publishes an independent history under a new session ID. The daemons keep operation receipts and ownership revisions locally.

**Audit across machines (accepted trade-off).** No single query spans all of the person's machines: each machine answers for the sessions it runs, and an audit or export covering several machines reads each one. The control plane holds no event payloads, which is the cost of a relay that sees no session content.

**Within-daemon ordering primitive.** For ordering events emitted by a single daemon across wall-clock discontinuities (NTP step, VM resume, a manual clock edit), the authoritative primitive is `session_events.monotonic_ns` — a BIGINT of nanoseconds since the daemon's start on `std::time::Instant`, per [Spec-013 §Clock Handling](../specs/013-persistence-and-recovery.md#clock-handling). Its zero point is the daemon's start and resets on every daemon restart, so it is strictly a within-process ordering primitive, never a cross-daemon one.

## Trust Boundaries

- Local SQLite stores machine-scoped execution truth and recovery data.
- The hosted account's database stores coordination truth, not local code-execution authority.

## Privacy and Data Protection

The person's messages and every queued message's body sit in the daemon's database as plain text, like every other column: a session event's personal fields, and a queue item's body on its `queue_items` row, whether a person's send — a message sent mid-turn among them — or an orchestration-authored prompt. Nothing in the daemon's database is encrypted by the app, and no credential is kept in it. `Delete old data` deletes a session's rows with SQLite's `secure_delete` on, so the freed pages hold nothing readable, and the write-ahead log is checkpointed with `TRUNCATE` once the delete commits ([Spec-020 §Ordering And Atomicity](../specs/020-data-retention-export-and-deletion.md#ordering-and-atomicity)). `Erase all data` deletes the app's credential-store items and the store.

## Schema References

- [Local SQLite Schema](./schemas/local-sqlite-schema.md) — canonical DDL for daemon-local tables
- [Hosted Account Schema](./schemas/hosted-account-schema.md) — canonical DDL for control plane tables
- [Cross-Plan Dependency Graph](./cross-plan-dependencies.md) — the forward build order for plan phases that have not shipped yet

## Schema Evolution

Each database has one schema, created whole when it is first opened: the daemon's Local SQLite schema and the hosted account's SQLite schema. A feature changes the table or column and its callers together. Every table in the daemon's schema is `STRICT`.

## Cross-Version Compatibility

The schema (above) is distinct from **wire-format** compatibility between a user's own devices and the machine when they run different versions. The schema answers "what does one database hold?" Wire-format compatibility answers "how do a phone, a laptop app, and the machine's service at different versions interoperate during a session?"

A user updates each device and each machine on its own schedule, and a self-hosted deployment updates on yet another per [ADR-019: V1 Deployment Model and OSS License](../decisions/019-v1-deployment-model-and-oss-license.md), so a session driven from a stale device against a freshly updated machine is the normal case, not an edge case. The wire format carried between a user's endpoints — `EventEnvelope` defined in [Spec-005](../specs/005-session-event-taxonomy-and-audit-log.md) — is therefore evolved under a versioning contract specified in [ADR-017: Cross-Version Compatibility](../decisions/017-cross-version-compatibility.md).

Key properties the rest of the architecture depends on:

- **Wire version** is an envelope-level `EventEnvelope.version` field using semver string `"MAJOR.MINOR"`. Producer writes its own outgoing version at emit time.
- **Separate clients negotiate a protocol.** Each side offers its current protocol and the previous one when available. Without a common version the remote console is read-only and names the side that is behind. The local desktop requires its exact bundled service release. A session carries no version floor of its own.
- **Audit log is never rewritten.** Receivers encountering unknown event types persist the original bytes as **version stubs**, each retaining all its fields verbatim. A receiver that upgrades re-reads a stub's kept bytes with its own schema; nothing converts one version's shape to another's, and committed rows are never rewritten. Stubs also keep a newer service's events after the service is rolled back.
- **MINOR bumps are additive-only.** New optional fields, new event types, new enum values. Any semantic or structural break requires a MAJOR bump.
- **Version stubs are never compacted.** A stub keeps its bytes until its session is deleted, so a post-upgrade rebuild is lossless.

See [ADR-017 §Decision](../decisions/017-cross-version-compatibility.md#decision) for the full semantics and [ADR-017 §Reviewer Checklist for MINOR Bumps](../decisions/017-cross-version-compatibility.md#reviewer-checklist-for-minor-bumps) for the author discipline that governs each additive bump.

## Failure Modes

- Local SQLite corruption prevents rebuild until repaired or restored.
- Projection lag causes stale reads even when canonical events exist.

## Related Domain Docs

- [Session Model](../domain/session-model.md)
- [Queue And Intervention Model](../domain/queue-and-intervention-model.md)
- [Artifact Diff And Approval Model](../domain/artifact-diff-and-approval-model.md)

## Related Specs

- [Session Event Taxonomy And Audit Log](../specs/005-session-event-taxonomy-and-audit-log.md)
- [Artifacts Files And Attachments](../specs/012-artifacts-files-and-attachments.md)
- [Persistence And Recovery](../specs/013-persistence-and-recovery.md)
- [Observability And Failure Recovery](../specs/018-observability-and-failure-recovery.md)

## Related Architecture Docs

- [Cross-Plan Dependency Graph](./cross-plan-dependencies.md) — the forward build order and the dependency edges between unshipped plan phases

## Related ADRs

- [SQLite Local State And Hosted Account](../decisions/004-sqlite-local-state-and-hosted-account.md)
- [Shared Event-Sourcing Scope](../decisions/016-shared-event-sourcing-scope.md) — V1 per-machine local event logs; no shared log
