# Spec-018: Observability And Failure Recovery

| Field | Value |
| --- | --- |
| **Status** | `approved` |
| **NNN** | `018` |
| **Slug** | `observability-and-failure-recovery` |
| **Date** | `2026-04-14` |
| **Author(s)** | `Codex` |
| **Depends On** | [Persistence And Recovery](../specs/013-persistence-and-recovery.md), [Observability Architecture](../architecture/observability-architecture.md), [Data Architecture](../architecture/data-architecture.md) |
| **Implementation Plan** | [Plan-017: Observability And Failure Recovery](../plans/017-observability-and-failure-recovery.md) |

## Purpose

Define the contract by which the person detects failures, diagnoses them, and recovers from degraded runtime conditions.

## Scope

This spec covers failure categories, the daemon's health signals and where each is read, the product's retry rules, an app and its service on different versions, and degraded-mode behavior.

## Non-Goals

- Full incident response procedures
- Specific dashboards or vendor tooling
- Business analytics

## Domain Dependencies

- [Run State Machine](../domain/run-state-machine.md)
- [Queue And Intervention Model](../domain/queue-and-intervention-model.md)
- [Artifact Diff And Approval Model](../domain/artifact-diff-and-approval-model.md)

## Architectural Dependencies

- [Observability Architecture](../architecture/observability-architecture.md)
- [Data Architecture](../architecture/data-architecture.md)
- [ADR-003: Daemon Backed Queue And Interventions](../decisions/003-daemon-backed-queue-and-interventions.md)
- [ADR-004: SQLite Local State And Hosted Account](../decisions/004-sqlite-local-state-and-hosted-account.md)
- [ADR-005: Provider Drivers Use A Normalized Interface](../decisions/005-provider-drivers-use-a-normalized-interface.md)

## Required Behavior

- The daemon must keep health and failure signals for itself, provider drivers, rebuild state, queue state, control-plane connectivity, and run latency and run duration distributions, and it gives them out in two places, neither of them a console read: its diagnostic logs and `sidekicks daemon status`. No `health.*` read serves the console. Settings › Runtime shows the service's status as its supervisor reports it, and reads the service's processor and memory when the page opens and again on `Check again`, each reading stamped with its time, never on a timer.
- A failed recovery is never silent. A provider-session recovery that fails leaves the session showing that the provider ended, with `Restart`; a projection rebuild that fails is healed first, and a session whose history still cannot be read opens read-only at its last good point, named on Settings › Runtime, per §Fallback Behavior.
- The person must be able to distinguish:
  - transport failure
  - provider failure
  - local persistence failure
  - projection failure
  - policy or approval blockage
- The person must be able to distinguish canonical `RunState` from derived health signals, failure categories, and recovery conditions.
- Degraded modes must be explicit and must preserve as much read visibility as possible.
- Non-canonical observability payloads such as driver raw events, raw command output, high-volume tool traces and the workflow engine's event record must use explicit bounded retention separate from canonical event and failure-detail retention.
- Losing the connection to the local daemon must be one explicit reading in one place — never a banner, a toast, a modal, or a badge. In the console that place is the session's working line: it turns amber, its three lights stepping while the connection is being retried and holding still once retrying has stopped, reads `Connection lost` where the action words stand, says `Reconnecting…` while the connection is still being retried and `Not connected.` once retrying has stopped, keeps the elapsed clock of a turn that was under way and omits it on an idle session, and carries a `Retry` at its right that asks for the connection again and says so while it tries. Nothing is said while the connection is healthy — no green line, no `Connected` word — and the reading raises no notification and no second mark anywhere ([Spec-017 §Required Behavior](017-notifications-and-attention-model.md#required-behavior)). It arms only once the daemon has answered at least once since the client started, so a client started into an outage reports a daemon that would not start rather than a connection that was lost.
- A connection gap must not empty what was already read. No session row dims, grays, moves, or leaves its list; no pane closes; no control is disabled; a draft keeps its text; a surface holding last-read facts keeps them until the daemon has re-read them rather than drawing its own empty state; and a list that could not be refreshed says only that it could not be refreshed. When the connection returns, the reading goes back to what it showed before, or away if nothing was running.
- A provider process that ends on its own under a running session is restarted by the daemon, and stated only where the crash changed something for the person. The daemon starts it again on the same session — the first restart at once, each further one waiting twice as long as the one before, starting at 1 second — while the session's working line reads `Reconnecting…`; a restart that brings back a session whose running turn the crash ended lands one `providerRestarted` row there, and any other restart lands nothing, only the daemon's diagnostic log naming it. An account's Codex service is restarted on the same waits and stopped by the same count. A Codex service the daemon started that stays alive but answers nothing for 2 minutes — no redial answering since its connection dropped, or no reply to a request on its open connection, any message from it clearing the count — is ended by the daemon and counted as a crash: it is restarted on the same waits with its conversations resumed, its restart logged as a crash's is, naming the silence instead of an exit, and a service the daemon only joined is never ended. Two-minute silences can never fall five within three minutes, so the fifth such end within thirty minutes also ends the restarts, its row reading that Codex stopped answering, with no reply for 2 minutes. The daemon counts the crashes in a sliding three-minute window, and the fifth crash within three minutes ends the restarts; only then is the failure stated on the session, in a row of the conversation that names the provider and carries the exit code or signal the daemon observed, or the silence it ended the service for — never one the product composed — and nothing ends it. The session's next send starts the provider again on the same session before it writes its message, clearing the count, and is refused at once naming the provider, writing nothing, when that start's process ends again; the process back, the session gets one `providerRestarted` row. On an account's Codex service one such start, from any of its sessions, brings the service back for all of them. A message waiting to be sent stays waiting after an automatic restart until the person sends it, and the send that starts the provider again goes as the next turn in its session, while on a Codex service every other session's waiting messages keep waiting until the person sends them there; a session's move to an updated provider build lands no row, its `<Provider> updated` line above the composer saying it. Each crash under a running turn ends that turn where it was and leaves one record in the session's transcript, `Turn ended`, carrying the exit code or signal and the last output the process produced before it went, so a person can tell whether restarting will help: live calls stop at the figure they reached, the approval the process held dies, the command it was waiting on ends, and the agents it had dispatched end with it — each reading as having ended with the process rather than as having been stopped by a person. A turn a silent Codex service's end cut carries the silence where a crash's carries the exit code or signal, its record reading `Turn ended · Codex stopped answering · no reply for 2 minutes`. On a shared Codex service only the sessions whose running turn the crash ended get that record, and a crash with no turn running shows nothing. A turn a crash ended is never silent, never attributed to a person, and never reported as an interruption.
- A provider process the daemon slept is not a failure, and nothing on screen reports it. An idle Claude Code session is slept once it has been idle for 30 minutes and holds nothing the stop would end — no turn running, no message queued, no approval or question open, no background task, no pending wake-up or session-only scheduled job, no side question and no voice call. The next message to it wakes it through Claude Code's own resume on the same conversation, account, folder, settings and permission level, with nothing on screen: no banner, no row. Codex is never slept, and no process is stopped for memory pressure.
- The app and the service accept being one version apart: each app accepts the service version before its own. Outside that range the console is read-only, and the session's working line names in words the side that is behind — the background service or the app — with a press that opens its fix: the service update on Settings › Runtime, or the app update on Settings › General. There is no separate banner for it.
- The product's retry policy is the providers' own retries plus three bounded rules of the daemon's, and nothing else:
  - Claude Code retries a rate limit or an overload itself: ten tries over about three minutes, shown as `Retrying…` on the working line, and when they give out the turn ends with `<Provider> did not answer · Try again`. Codex retries a transport error itself, shown the same way. Neither Claude Code nor Codex retries a plan limit.
  - The daemon retries a failed read for a pane — a diff, a file's lines, a directory listing — once, after 100 ms, before anything reaches the screen.
  - The daemon restarts a provider process that ended on its own — a session's Claude Code process, or an account's Codex service with its conversations resumed — at once and then on waits that double from 1 second, and leaves it down at the fifth crash within three minutes, when each of its sessions shows that the provider ended, with `Restart`. An account's Codex service the daemon started that answers nothing for 2 minutes is ended and restarted the same way as a crash, and left down at its fifth such end within thirty minutes, each of its sessions showing that Codex stopped answering, with `Restart`; a service the daemon only joined is never ended.
  - Nothing retries a turn on the person's behalf: `Try again` and `Restart` are the person's own acts.

  A driver marks a failure non-retryable and never defines a retry budget of its own.

## Default Behavior

- A run's failure detail, carried on its run event, remains durable after the diagnostic log files that hold raw payloads are deleted.

## Fallback Behavior

- If projection rebuild fails, the daemon repairs the session before giving anything up, and a session whose history still cannot be read opens read-only at its last good point; only that session refuses new mutable work, and every other session keeps working ([Spec-013 §Fallback Behavior](./013-persistence-and-recovery.md#fallback-behavior)).
- If provider recovery fails, the affected run remains visible in canonical state `failed` with `providerFailure` detail and `recoveryNeeded` condition rather than disappearing.
- If bounded diagnostic payload retention has expired, diagnosis must fall back to canonical events and the run event's failure detail rather than failing closed.

## Interfaces And Contracts

- No `health.*` method exists. What a runtime surface prints about the service — whether it is answering, since when, its version, and how much of the machine's processor and memory it uses, each reading with the time it was taken — is `daemon.status.read` ([Plan-005 §Phase R1 — Namespace Handlers](../plans/005-local-ipc-and-daemon-control.md#phase-r1--namespace-handlers)), which Settings › Runtime and `sidekicks daemon status` read, backed by the supervisor's own status.
- A run's failure carries its machine-readable failure category on the run's state-transition event, with the recovery condition where one applies. For a provider process that exited, the session's record carries the exit code or signal the daemon observed and the last output the process produced, so the one-line statement is not the only evidence of why it went.
- See [API Payload Contracts](../architecture/contracts/api-payload-contracts.md) for typed request/response schemas.
- See [Error Contracts](../architecture/contracts/error-contracts.md) for error response schemas and error codes.

## State And Data Implications

- Failure and recovery signals must be derived from canonical state and observability pipelines.
- Recovery actions and outcomes must be auditable.
- Raw diagnostic payloads are non-canonical observability records with bounded retention and must not become the only source for audit or recovery truth.

## PII in Diagnostics

Diagnostic pipelines (driver raw events, raw command output, tool traces, the workflow engine's event record) carry PII-carrying content by default of their purpose — they capture the full model prompt, the full command arguments, the full tool-call result — so the baseline question is not _"does this carry PII"_ but _"what redaction and retention discipline keeps diagnostics from holding the person's content after they deleted it."_ This section establishes that discipline as a required-behavior policy; Spec-020 owns the storage-and-erasure side.

### Required Behavior (policy)

- **Nothing leaves the machine.** The daemon runs no telemetry exporter and sends no diagnostic content to any sink off the machine. The providers' own telemetry is pointed at the daemon on this machine; none of it is forwarded to a telemetry destination the person set. Each Claude Code process and each Codex launch exports under a token of its own, refused once its process ends, so a record under a token is placed only on that process's or launch's own sessions and a record naming another's is dropped and counted; a hook command the person set inherits its Codex service's token with the person's own trust, and its reach ends at that service's own sessions. The service's own diagnostic logs keep only the records pricing reads (Codex's completed-response record, Claude Code's request span and its `api_request` record), with `user.email`, `user.account_id`, `user.account_uuid` and `organization.id` removed, and never a tool record or its arguments; the whole export is logged only while `Record raw provider messages` is on. Both drop past `Keep diagnostic logs for`. Each request the daemon prices from it becomes an event on its session, the same spend event stream-priced requests write, so the inspector's `Cost` section counts it; it is never a transcript row. While a provider's export does not reach the daemon, as when an organization's managed settings send it elsewhere, Codex's off-stream requests are priced from their rollout files and Claude Code's helper requests from their transcript files, at the same rate table; the on-screen line names only a file that cannot be read. A process's export status reads `stopped` when a settled turn that made at least one model request brings no export within two of that process's export intervals; its next export clears it, and a turn with no request leaves it as it was. A rollout is named as unreadable only once a settled turn with a request still leaves no record, and the name clears when the file yields one. A crash report is built on the machine that crashed, stripped of personal data there, and kept there under `Keep crash reports`.
- **Bounded local retention.** Local diagnostic buckets (`driver_raw_events`, `command_output`, `tool_traces`, and `workflow_engine_events`, the files the workflow engine's event record of [Spec-015 §Engine event record (SA-40)](015-workflow-authoring-and-execution.md#engine-event-record-sa-40) writes, and the service log (`logs/service-<time begun>.log`, one begun at each start, each day and at 16 MiB, [Spec-006 §Required Behavior](006-local-ipc-and-daemon-control.md#required-behavior)), per [Spec-020 §PII Data Map](020-data-retention-export-and-deletion.md#pii-data-map) bounded-retention tier) are log files in the daemon's data folder, never database tables, and MUST apply a 7-day TTL by default. `Keep diagnostic logs for` sets the TTL and takes any period.
- **Bound and erase.** Every diagnostic log file MUST be deleted whole once it is past `Keep diagnostic logs for` ([Spec-020 §Erasure Paths](020-data-retention-export-and-deletion.md#erasure-paths) Path 3), and `Erase all data` deletes it with the data folder. A diagnostic pipeline that keeps PII-carrying records outside both is a spec violation. There is no per-person flush.
- **The two diagnostic switches record only while on.** `Record traces` and `Record raw provider messages`, on Settings › Runtime, are both off by default. While `Record traces` is off nothing is written to `tool_traces`; while `Record raw provider messages` is off nothing is written to `driver_raw_events`, the folder the page names. While it is on, `driver_raw_events` holds every message a provider sends the daemon, word for word, so a turn the daemon translated wrongly can be debugged: each line Claude Code writes on its output and each frame Codex sends on its socket is kept as read, before the daemon reads it. While `Record traces` is on, `tool_traces` holds each tool call whose result arrives, its arguments and result as the provider gave them. Each log they write is a diagnostic log under the bound and the erase above.

### Cross-Reference To Spec-020

- [Spec-020 §PII Data Map — bounded-retention tier](020-data-retention-export-and-deletion.md#pii-data-map) — owns the durability-and-retention side of the diagnostic buckets
- [Spec-020 §Erasure Paths — Path 3](020-data-retention-export-and-deletion.md#erasure-paths) — owns the age bound and the erase for the bounded-retention diagnostic tier

## Example Flows

- `Example: The Codex service for one account dies while one of its three sessions is running a turn. The daemon restarts it at once and resumes its conversations, with no row for the restart: the session whose turn the crash ended shows Turn ended · Codex ended unexpectedly with its cause in words, and the two idle sessions show nothing. It crashes four more times within three minutes, so the daemon leaves it down: each of its sessions shows that Codex ended, with Restart, and nothing restarts it until the person presses Restart. Another account's service stays up but stops answering: two minutes after it last sent anything, the daemon ends it and restarts it the same way, and the session whose turn the end cut shows Turn ended · Codex stopped answering · no reply for 2 minutes.`
- `Example: One session's projection rebuild fails on startup because one of its events cannot be read. The daemon copies its database aside, rebuilds the session again, and opens it at its last good point with History after 3:12 PM is damaged. This session shows everything up to it. at the top of its conversation; that session refuses new work until the person picks Continue from here or Delete session, and every other session keeps working.`

## Implementation Notes

- Observability is not separate from recovery; it is the mechanism that makes recovery safe to reason about.
- Failure categories should be enumerable and stable for automation and operations docs.
- A session held read-only at its last good point is preferable to silent partial mutation during uncertain recovery state, and holding one session never stops the others.
- Operational handling for policy and approval blockage is covered by approval-UX surfaces in Spec-010 and is not a separate runbook in V1.

## Pitfalls To Avoid

- Treating all failures as generic provider errors
- Accepting new mutable work during uncertain rebuild state
- Hiding recovery failures behind silent retries only

## Acceptance Criteria

- [ ] No `health.*` method is registered, and Settings › Runtime shows the service status from `daemon.status.read`, with processor and memory read only when the page opens and on `Check again`.
- [ ] A Claude Code session slept after 30 idle minutes wakes on the next message with no banner and no row, and a Codex session is never slept.
- [ ] An app running against the service version before its own works normally; with any other pair of different versions the console is read-only and the working line names the side that is behind, with a press that opens its fix.
- [ ] A provider process — a session's Claude Code process or an account's Codex service — that crashes five times within three minutes is not restarted after its fifth crash until the person presses `Restart`, and no turn is retried except by `Try again` or `Restart`.
- [ ] An account's Codex service the daemon started that stays alive but answers nothing for 2 minutes is ended, counted as a crash and restarted with its conversations resumed; its fifth such end within thirty minutes leaves it down with a row saying Codex stopped answering, with no reply for 2 minutes, until the next send starts it again; a service the daemon only joined is never ended.
- [ ] Recovery failures remain visible and auditable until resolved.

## Open Questions

None.

## References

- [Persistence And Recovery](../specs/013-persistence-and-recovery.md)
- [Observability Architecture](../architecture/observability-architecture.md)
- [Data Architecture](../architecture/data-architecture.md)
