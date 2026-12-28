# Session Model

## Purpose

Define `Session` as the primary domain object and the durable boundary for all product activity.

## Scope

This document defines what a session contains, how it behaves, and how it relates to adjacent concepts.

## Definitions

- `Session`: the app's primary object, the top-level container for runtime, communication, and work state, holding the lead and its helpers, owned by one user.
- `SessionState`: the lifecycle state of the session itself, not the state of any specific run.
- `local-only`: a connectivity state in which a session stays fully usable on the machine that runs it while that machine has no relay connection; the user's other devices reach the same session again once the connection is back, and a device whose channel already runs on a direct path to the machine keeps reaching it meanwhile.

## What This Is

A session is the durable container that holds:

- agents
- runs
- queue items and interventions
- the workspace it is bound to
- approvals and artifacts

## What This Is Not

- A session is not a provider thread.
- A session is not a UI tab or screen route.
- A session is not a single repository or workspace.
- A session is not a single run.
- A session does not become a different root object when it is operating in `local-only` continuity.

## Invariants

- Every core runtime and communication record belongs to exactly one session.
- Session identity remains stable across reconnects, client restarts, and transport changes.
- One machine at a time can run a session. [Move or copy](../specs/027-remote-control.md#moving-or-copying-a-session) requires an explicit choice. Move keeps the ID and changes the execution owner. Copy creates an independent session linked to its origin.
- A session may host multiple active runs at the same time.
- A session may outlive the presence of any currently connected client.
- Opening a live session from another of the user's devices opens the existing session on the machine that holds it; it never clones or forks the session.
- `local-only` continuity must not create a second session identity or a separate session type.

## Relationships To Adjacent Concepts

- [User And Device Model](./user-and-device-model.md) describes who owns the session and which devices drive it.
- `Machine` is the computer that runs the session. Only a confirmed Move changes this relationship.
- `Agent` and `Run` describe who executes work and which stretch of an agent's work is in progress ([Agent And Run Model](./agent-and-run-model.md)); each agent's runs continue its provider conversation.
- `RepoMount`, `Workspace`, and `Worktree` describe the code-bearing execution contexts used by runs inside the session.
- `local-only` describes a connectivity state of the one session; it is not a second root model and not a second kind of session.

## State Model

| State | Meaning |
| --- | --- |
| `provisioning` | The session exists but its initial storage on the machine that runs it is not yet ready. |
| `active` | The session is usable for communication and execution. |
| `archived` | The session is retained for history but no longer accepts normal active work. |
| `closed` | The session has been intentionally terminated and is not resumable without explicit restoration. |
| `purgeRequested` | The person has pressed `Delete old data` and the session is among those it removes, or `Delete session` on it. The session row is locked against further modification while the files only this session names are deleted. The purge then deletes the row, with SQLite's `secure_delete` on, so the freed pages hold nothing readable, checkpoints the write-ahead log with `TRUNCATE` once the delete commits, and unlinks the artifact payloads no surviving manifest names after that commit; no state follows, because no row survives to hold one. A failure before that deletion leaves the row `purgeRequested`, to be retried. Purge is irreversible. |

Allowed transitions:

- `provisioning -> active`
- `provisioning -> archived`, when the person archives a session whose create has not finished, a plan hand-off's fresh session among them, which ends the hand-off, or when the project's repository is detached before the session's create finished, so the session has nowhere left to run and its create is never finished
- `provisioning -> closed`, when the person closes a session whose create has not finished; it has no provider leg to end
- `provisioning -> purgeRequested`, when the person presses `Delete session` on a session whose create has not finished
- `active -> archived`
- `active -> closed`
- `archived -> active`
- `archived -> provisioning`, when the person unarchives a session archived before its create finished: it returns to the state it left, and its create's finish runs again at once and takes it on to `active`
- `archived -> closed`
- `closed -> purgeRequested`, also when the person presses `Delete session` on a session closed before its create finished
- `archived -> purgeRequested`, also when the person presses `Delete session` on a session archived before its create finished

## Session Identity And Local-Only Continuity

Every session is created and held by the daemon of the machine that runs it; the control plane keeps no session record. `local-only` continuity is therefore a connectivity state of that same session, not a mode it has to leave or reconcile:

1. **Session IDs are daemon-assigned UUID v7** per [RFC 9562](https://www.rfc-editor.org/rfc/rfc9562.html) (Standards Track, May 2024). UUID v7 is lexicographically sortable by creation timestamp, so sessions stay orderable by when they were created.
2. **The daemon generates every session ID.** A session is fully functional with no control-plane contact, and its ID never changes.
3. **`provisioning -> active` happens on the machine.** It runs once the session's initial storage on its machine is ready, and never waits on the control plane.
4. **The user is derived from the account.** One account owns the machine, so the owner of every session on it is that account's user ([User And Device Model §Session Ownership](./user-and-device-model.md#session-ownership)).
5. **Reaching the session from another device changes nothing about it.** While the machine has no relay connection the session is in `local-only` continuity; once the connection is up, the user's other devices open the same session on its machine, and a device whose channel already runs on a direct path keeps it open through a relay outage. Nothing is promoted, copied or re-created.

State-machine precedent for the `provisioning -> active` split: Kubernetes Pod (`Pending -> Running`) and Amazon ECS (`PROVISIONING -> PENDING -> ACTIVATING -> RUNNING`) both treat creation-time resource allocation as a distinct pre-ready phase from steady-state operation.

## Example Flows

- Example: A user creates a new session around a repository on one of their machines and starts an implementation run. All later messages, approvals, diffs, and artifacts remain inside that same session, even after a Move.
- Example: A device reconnects after a transport failure. The session remains `active`, and the device reopens the existing session instead of creating a second one.
- Example: A user starts work while their machine has no relay connection. The session is the same domain object in `local-only` continuity, fully usable on that machine, and the user's other devices open it once the connection is back, or at once where a device's channel already runs on a direct path to the machine.

## Edge Cases

- A session can have no repository mounts and still be valid for planning, discussion, or review-only activity.
- A session may be archived with unresolved historical approvals or failed runs; archival does not rewrite history.
- A session may temporarily remain usable only in `local-only` continuity during control-plane outage; that does not imply a different lifecycle model.

## Related Domain Docs

- [Trust And Identity](./trust-and-identity.md) — a session owns no key: its rows sit in the daemon's database as plain text, and a purge deletes them with SQLite's `secure_delete` on, with a `TRUNCATE` checkpoint after commit. No session event rotates a key. The encryption between a device and a machine is not a session's: one Noise channel joins a device and a machine and carries every session on that machine, with a fresh handshake on every connection and every 10 minutes on a long one and the old keys erased ([security-architecture.md §Relay Authentication And Encryption](../architecture/security-architecture.md#relay-authentication-and-encryption)). A channel's keys belong to a connection, not a session, so no key is tied to a session's end.

## Related Specs

- [Session Core](../specs/001-session-core.md)
- [Session Event Taxonomy And Audit Log](../specs/005-session-event-taxonomy-and-audit-log.md)
- [Spec-020: deleting, erasing and exporting data](../specs/020-data-retention-export-and-deletion.md)

## Related ADRs

- [Session Is The Primary Domain Object](../decisions/001-session-is-the-primary-domain-object.md)
- [Local Execution Shared Control Plane](../decisions/002-local-execution-shared-control-plane.md)
