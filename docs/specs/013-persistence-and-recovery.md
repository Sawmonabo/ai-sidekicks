# Spec-013: Persistence And Recovery

| Field | Value |
| --- | --- |
| **Status** | `approved` |
| **NNN** | `013` |
| **Slug** | `persistence-and-recovery` |
| **Date** | `2026-04-14` |
| **Author(s)** | `Codex` |
| **Depends On** | [Data Architecture](../architecture/data-architecture.md), [Run State Machine](../domain/run-state-machine.md), [Session Event Taxonomy And Audit Log](../specs/005-session-event-taxonomy-and-audit-log.md) |
| **Implementation Plan** | [Plan-012: Persistence And Recovery](../plans/012-persistence-and-recovery.md) |

## Purpose

Define the persistence contract that allows restart recovery, rebuilds, and durable local execution truth.

## Scope

This spec covers local persistence, shared coordination persistence, recovery rules, and rebuild expectations.

## Non-Goals

- Full operations procedures
- Detailed schema design
- Provider-driver internal persistence formats

## Domain Dependencies

- [Session Model](../domain/session-model.md)
- [Run State Machine](../domain/run-state-machine.md)
- [Queue And Intervention Model](../domain/queue-and-intervention-model.md)

## Architectural Dependencies

- [Data Architecture](../architecture/data-architecture.md)
- [Observability Architecture](../architecture/observability-architecture.md)
- [ADR-003: Daemon Backed Queue And Interventions](../decisions/003-daemon-backed-queue-and-interventions.md)
- [ADR-004: SQLite Local State And Hosted Account](../decisions/004-sqlite-local-state-and-hosted-account.md)

## Required Behavior

- Each machine must persist canonical local execution state in a durable local store.
- The default local execution store must be SQLite with WAL and foreign keys enabled.
- The hosted account's store is SQLite: inside the relay's account object on the Workers relay, and a SQLite file on a self-hosted relay ([Deployment Topology §Account Storage](../architecture/deployment-topology.md#account-storage)).
- Canonical local execution data must include session events, queue state, approvals, runtime bindings, command receipts, and the file checkpoints a restore reads from.
- **The daemon keeps a file checkpoint store per session.** Before the agent or any of its children edits a file — `Write`, `Edit` and `NotebookEdit` on Claude Code, `apply_patch` on Codex — and at every prompt that starts a turn, the daemon copies that file aside as it was, one copy per content version, through the pre-tool hook it registers to hold a run for a pause: one mechanism, never a second interception path. A file created since the checkpoint is recorded as new and removed on undo. The copies are held with the session **outside the checkout**, so they never appear in a diff and survive a working-folder move; a chat's managed workspace is its checkout, so a chat's copies sit outside that workspace too. Every checkpoint of a session is kept for the session's life, removed only by an undo or by deleting the session or its data, and the checkpoints survive a resume and a restart. They are the only thing a file restore reads from, on every provider. A checkpoint copy holds an edit at most 5 ms at the 99th percentile for a file up to 1 MiB, on a 5,000-file checkout and a session of up to 10,000 edits over 1,700 files, and a turn-boundary snapshot takes at most 150 ms, from a copy of the index, at the turn boundary only. The copies are part of the session's own data: they are deleted whole when the session is purged and retained when it is archived, as a chat's managed workspace is ([Spec-001 §Required Behavior](./001-session-core.md#required-behavior)), and provable destruction of their contents is never claimed.
- **What a shell command writes is inside the store, on every provider.** Around every command an agent or any of its children runs, the daemon captures the working folder twice, itself and outside every sandbox: before the command starts, holding the start until the capture is written, and when it ends, holding nothing. On Claude Code the daemon's command wrapper runs as `CLAUDE_CODE_SHELL_PREFIX`, after Claude Code's permission decision: it signals `starting`, waits for `go`, which the daemon answers once the before-capture is written, and signals `exited` with the exit code as it exits. On Codex the daemon's relay in front of `codex exec-server` holds an approved `process/start` until the before-capture is written and forwards `process/exited` at once. A command an agent types into one of the session's shells is captured by the daemon itself, before it writes the command, holding the write until the capture is written, and at the command's end mark. Every path that differs between the two captures enters the store as an ordinary copy under the checkpoint of the prompt that started the turn — its content before the command, or, for a file the command created, a record that it is new and is removed on undo — so the dry run, the restore and the skip rules hold unchanged for both legs. For each path changed after a point, the earliest version recorded after that point supplies its content, whichever leg recorded it. A capture that fails, or a service that does not acknowledge `starting` within 10 s, lets the command run uncovered; the wait counts against the Bash call's own timeout, so a 5 s timeout moves the command to the background. The dry run names such a command `ran while the service could not capture it`. Budget: before a command, at most 125 ms median (200 ms at the 99th percentile) on a 5,000-file checkout and at most 350 ms median (450 ms at the 99th percentile) on 50,000 files; after it, about 1.2 ms per changed file, off the agent's path.
- **Every git capture lives in its owner's capture folder, never the person's `.git`.** Each owner — a session, or a workflow run — has one capture folder, and the per-command captures, which have no ref, and the turn snapshots and a workflow run's points, with their refs inside it, are written into it; a workflow run's canceled wave is captured there as a tree with no ref, whose read answers its commit, tree and base. A capture is a git tree written from the owner's scratch index, seeded once from a copy of the repository's own index and kept between captures so only what changed is hashed, with `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES` (the repository's objects, attached to each call) set, so every object it writes lands in the folder; diffs and before-images read it with the repository's objects as an alternate. After each capture, the objects it borrows from the repository beyond its base commit's tree are packed into the folder, so a `git gc` in the repository never takes one; nothing is written into the person's `.git`. A capture whose own pack fails is kept by the service, and the folder's next fold or sweep packs it again on its base commit's tree before any fold, since a fold packs a capture's loose tree without what it borrows; the service forgets it once that pack succeeds, or at once when its tree is gone, and packs it whole when its base is gone. The record lasts the daemon run, so a run's first sweep of a folder packs every loose object written before the run began, at any age, and no capture's fold runs on a folder before that sweep has read it. A pack that reaches an object gone from both the folder and the repository logs the gone objects and packs the rest, so one gone object stops no later pack. The service's sweep, at its start and hourly, packs the trees of captures whose base commit the repository no longer reaches and folds each folder's packs from its own objects only, never on the edit or the turn path, and the owner's purge deletes the folder. When a run's refs are deleted from a capture folder that stays, the deletion marks the folder, and the next sweep repacks it, with nothing attached, from every capture the store still holds there (its snapshot refs, the command windows' recorded captures and the kept indexes' entries), leaving as it is a pack written or touched within the hour, so the deleted run's objects go and no capture a ref or a row names is lost. The recipe is [Spec-008 §Turn-Boundary Snapshots](./008-worktree-lifecycle-and-execution-modes.md#turn-boundary-snapshots)'s.
- **Large files and ignored folders.** A file over 10 MiB is never hashed into a capture: the daemon keeps a copy-on-write clone of it, which takes no space until the file changes, and at a command's after-capture a large file whose size or times changed has that clone as its store copy. On a volume that cannot clone (ext4, NTFS), a large file a command changed is never copied and is named `too large to keep`, so no command waits on a large copy. A checkout on another volume than the session's own data keeps its clones on the checkout's volume, in the user's own hidden, owner-only folder `<top>/.ai-sidekicks-<uid>/<session>/` at that volume's top, or, where the top cannot take it, in the highest folder above the checkout the user owns on that volume; the folder goes with the session's purge. A checkout at its volume's top has no such place, so nothing is written there, and a large file a command changed is skipped and named in the dry run as having no place on its volume. Folders the project ignores are never put back by an ordinary undo; the dry run names them instead. Files a command wrote outside the working folder or inside a submodule are not put back, and the dry run says so.
- **Two sessions in one folder keep their changes apart.** Captures of one working folder run one at a time, across every session working in it, so no command starts inside another's capture. An undo puts back only what its own session changed — its edit tools' copies and its own commands' windows. A path in that set that another session also changed since the point is named `also changed by <session>` and left as it is unless the person includes it; a path only the other session changed never enters the undo.
- **The conversation half of an undo is the provider's own cut.** A point before the conversation's last compaction is undone the same way as any other point, and the undo holds after a restart; how the daemon gets there on each provider stays inside the daemon, the session keeps its identity, and nothing on the screen names a provider session, a copy or a restart ([Spec-003 §Driver-Level Rollback Mechanics](./003-queue-steer-pause-resume.md#driver-level-rollback-mechanics)). A turn too long to fit even after compaction is cut at once with the same verb — `rewind_conversation` on Claude Code, `thread/revert` on Codex — and handed back as a failed send.
- Restart recovery must attempt:
  1. projection rebuild from canonical events
  2. restoration of runtime bindings
  3. resumption or explicit failure transition for in-flight runs
- A rebuild must be possible without client memory or ad hoc transcript reconstruction.
- The daemon never waits for a screen and drops nothing for it. A screen that falls behind receives every change late from the daemon's record by cursor, never a hole; a screen too far behind the record's head, by the measure [Spec-006 §Required Behavior](006-local-ipc-and-daemon-control.md#required-behavior) sets, is sent one frame with no changes carrying the head cursor and takes one snapshot read, a catch-up that never moves the reader.

## Default Behavior

- Local mutable operations are blocked if the local durable store is unavailable.
- Recovery runs automatically at every daemon start. The daemon takes no write until recovery has listed the sessions it must rebuild; from then each listed session refuses the calls that name it until it is rebuilt and its runs settled, a call that names no session waits for recovery to end, since it may reach any session, and every other session takes its writes while recovery goes on. A session a stop intent names refuses the calls that name it until the whole recovery pass ends, not only until its own runs are settled.
- Recovery prefers adopting existing live provider sessions where possible before using stored resume handles.
- Projection reconstruction completes strictly before any provider-facing action: daemon startup finishes rebuilding a session's read state from the local log — and the recovery classification that depends on it — before any resume, reconciliation probe, or driver dispatch consumes that state, and the session takes no write until then; acting on a partially reconstructed projection is the ordering fault this gate closes.

## Fallback Behavior

- If a persisted driver handle cannot be resumed, the affected run must transition to `failed` with visible recovery failure detail rather than silently disappearing or restarting as a new run.
- **A run waiting on the person keeps waiting across a restart.** A run waiting on an approval or a question at a restart keeps its card or question open; its session is not opened and no process is spawned for it, and the person's answer opens it. The answer is acknowledged once its kept write returns. A continue that then fails moves the run back to the waiting state it had before the answer, gives the claim's marks back and posts the session notice. A paused lead continued in a session no process holds is opened plainly, and the provider's own continuation words go as its first user message. A scheduled run missed while a run was held is named in one line of the continuation text. A plan awaiting its verdict on Claude Code is not held this way: its request lives in the provider's process, which the restart ends, so the plan settles `open` and stays in the flow ([Spec-010 §Required Behavior](010-approvals-permissions-and-trust-boundaries.md#required-behavior)).
- On a resume that succeeds (`DriverResumeResult.status: 'resumed'` — a resume that fails follows the preceding bullet), the daemon compares the provider's record with its own by provider id at the grain of each step ([Spec-004 §Fallback Behavior](004-provider-driver-contract-and-capabilities.md#fallback-behavior)): the last point both agree on is the newest of the daemon's anchors — each turn's opening message id, which the provider records as its prompt's id, and each step's provider id — that the provider's active record holds, and each side is read past it. Nothing is decided on the person's behalf except the read-only case. Every resumed conversation is compared: the lead's, and each child conversation the daemon re-attaches by the id it kept at dispatch (a Codex helper thread, a bridged agent, a Claude Code task), where a child's divergence halts that child's run. The compare runs at every resume, the wake of a sleeping session included, as the same compare a restart runs, with one read of the provider's record per wake, so turns a person added by resuming the same conversation in their own terminal while the session slept are never silently discarded. **They agree:** the session continues. **The provider is ahead** — its record holds turns or tool calls the daemon never wrote down: the daemon reads the missing part from the provider's own record (Claude Code's session file; Codex's `thread/turns/list` and `thread/items/list`) and checks whether it only read. The daemon decides what only read, never a provider's verdict: a step only read when it is a reading tool on the driver's closed list (on Claude Code `Read`, `Glob`, `Grep`, `WebFetch`, `WebSearch`, `LSP` and the task readers), or a shell command whose line the daemon's own shell reader reads whole and finds running only programs from a short closed list of reading programs (`cat`, `ls`, `rg`, `git status`, `git log` and the like), each given only options from its own closed set that neither write a file nor run another program, with no redirect that writes a file, and whose working folder is unchanged since its last capture. A file edit, a tool server's call, a helper, any tool off the list, a line the reader cannot read whole, and every step of a turn the daemon did not start never count as only reading. A part that only read is added to the transcript as the provider recorded it and the session continues, with one faint row, `Added 2 steps from Claude Code's record after the restart`, recorded as `agent.run.recoverySteps.added {count, provider}` so it survives a reload. Any other part, one whose content cannot be read included, halts the run in `waitingForInput` with a `recoveryNeeded` `RecoveryCondition`, under the added rows, on one question, `Claude Code did more than this session recorded before the restart.`, with two choices: `Keep what it did` adds the rows and keeps the files it changed; `Undo to before it` cuts the conversation at the last point both records agree on, through the provider's own cut (Codex's `thread/revert`, Claude Code's `rewind_conversation`, or the fork and restart past a compaction), and restores the files from the checkpoint store for that point. **The daemon is ahead inside the last turn both hold** — it recorded steps past the last point both agree on that the provider's record never kept, such as a tool call the restart cut before the provider wrote it down: those steps end with cause `daemonRestart` and stay visible, marked `not in the agent's context`, recorded as `agent.run.recoverySteps.unseen {sessionId, runId, provider, fromSequence}` in the compare's own write, and the session continues with no question. **The daemon is ahead** — the provider's record is missing turns the daemon holds: the run halts on `Claude Code's record is missing the last 3 turns.`, with two choices: `Continue from Claude Code's record` keeps the daemon's extra rows visible, marked `not in the agent's context`; `Continue with a hand-over` opens a new conversation with the hand-over brief, the provider switch's own path. When the provider and the daemon are both ahead, the provider part's question is asked first: after `Keep what it did` the daemon-ahead question follows, and `Undo to before it` cuts the daemon's extra turns too; no third question exists. On Codex every line reads `Codex` in the provider's place. The halt is recorded as `agent.run.recovery.requested {sessionId, runId, provider, question}` in the same write that halts the run, the choice goes back as `agent.run.recovery.resolve`, and it is recorded as `agent.run.recovery.resolved`, the pair the refusal and usage-credits choices have. Both events ride the run-state subscription ([Spec-003](003-queue-steer-pause-resume.md)) as their own changes, so a run already `waitingForInput`, which writes no state row at the halt, still shows its question, and a subscriber that joins after the halt receives each run's open question — the newest `agent.run.recovery.requested` with no later `agent.run.recovery.resolved` — when its first read reaches the newest change. The halt surfaces on the existing owner-visible channels — that subscription, and the `blocked` recovery state on `daemon.status.read` (§Interfaces And Contracts) — never a new notification surface. In the session the question is drawn as a waiting card where the run stopped, the way an approval card is, with its question and two choices in the words above, and the run takes an entry in the attention list, in amber because a person is needed. The daemon's log stays authoritative ([ADR-016](../decisions/016-shared-event-sourcing-scope.md)): provider steps enter it only as rows the daemon appends, the daemon never silently re-emits locally recorded events into the provider session, never silently discards provider-side events, and never replays a crashed run into a fresh session.
- If an undo has to skip a file, the dry run names the count before anything moves and says which file and why — a symbolic link, a hard link, something that is not a file, a file whose folder moved, `too large to keep`, or `changed by a git command that moved the branch`, a file a command changed while HEAD moved, which put back against the moved branch would turn its commits into uncommitted reversals — and the rest are still put back. A skip is never silent and never cancels the undo. Whenever a command ran after the point, the dry run also carries two lines: `Folders the project ignores are not put back: <folders>.` and `Files a command wrote outside this worktree or inside a submodule are not put back.`
- **Damaged history heals first and never stops the rest of the app.** After a restart, a session whose stored history cannot be rebuilt is repaired before anything is given up: the daemon copies the database and its write-ahead log aside untouched, rebuilds that session's projection again from its events, and, where the file itself is damaged, recovers it into a fresh file with SQLite's own recovery (`sqlite3_recover`), checking the result with `PRAGMA integrity_check` before using it. Where the person keeps backups (§Backup Policy), a session the newest backup holds more readable events of takes its events from that backup instead; with no backup, or one that cannot be read, the recovery alone heals it. The service checks the file's structure with `PRAGMA quick_check` at every start but a new file's, in the service on a read-only connection of its own and its own thread, which a progress handler ends at a stop. After a clean stop that left the file as it was, or any run that ended without one, a crash of the machine or a power loss included, it opens at once and checks beside its work, since SQLite keeps every committed transaction across a crash and the service's checkpoints flush the drive; a file something else changed since a clean stop, or with no record of the last run, holds every write until the check finds it sound. A check that cannot run never fails a working service: writes go, the service reads as degraded with the reason in its log, and its next start checks again before it writes. While a damaged file is repaired the service answers that it is repairing, with how many of the damaged file's session events it has recovered while it can count them, and the app waits for it. Damage the check or any read or write meets restarts the service, and that start repairs the file before anything opens it. A file the recovery cannot heal is left as it is, never written, and the service does not start; its log names why and where the copy is. The same damage is copied aside once, however many starts meet it.
- **A session whose event still cannot be read opens at its last good point** — every event before the first damaged one — read-only, with one line at the top of its conversation, `History after <time> is damaged. This session shows everything up to it.`, and two actions: `Continue from here`, which makes that point the session's end so it takes new work again, and `Delete session`. The damaged events are kept aside with the copy, never deleted by the repair. `Continue from here` rewrites nothing: it appends one event at the log's next sequence naming the damaged range, and every read and every rebuild of the session skips that range from then on, so the damaged rows stay where they are as the quarantine; a rule's revoke event inside the range is still read, so damage never brings a revoked allow rule back into force ([ADR-016](../decisions/016-shared-event-sourcing-scope.md)).
- **A session with no readable event at all** shows in the list as `Damaged` with `Delete session` only.
- **Only that session refuses writes;** every other session and the rest of the app keep working, and Settings › Runtime names each damaged session. The whole service refuses writes only until the restart's recovery pass has listed the sessions it must rebuild, a write that names no session (a project's, a folder's or a worktree's, which can reach any session) until the pass ends, and every write while the local store is unavailable (§Default Behavior); a session the pass is still rebuilding refuses every write but the pass's own until it is rebuilt and the runs the restart left are settled, while every other session takes its writes.
- If shared control-plane storage is unavailable, local execution may continue for the machine's sessions, but operations that write shared control-plane state must fail explicitly.

## Interfaces And Contracts

- The machine's recovery state — healthy, rebuilding, degraded, or blocked — is a `recovery` field on `daemon.status.read`, which Settings › Runtime and `sidekicks daemon status` already call; there is no separate recovery read. Its session list names each damaged session: `degraded` with its last good point (the last readable event's sequence and time, and the first damaged sequence), or `damaged` when no event of it can be read. A write to such a session is refused `session.history.damaged`, and one to a session the pass is still rebuilding `session.rebuilding`; a write before the pass has listed what it rebuilds, one that names no session while the pass runs, or any while the store is unavailable, is refused `daemon.writeRefused`.
- **The two actions on a damaged session** are `session.recovery.continue {sessionId}` (`Continue from here`), which appends `session.damagedEvents.skipped {sessionId, fromSequence, toSequence}` and rebuilds the session from what is left, and `session.recovery.delete {sessionId}` (`Delete session`), which deletes the session's data whole. Each is refused `session.recovery.refused` for a session that is not damaged, and `Continue from here` also for one with no readable event; `Delete session` also deletes a session whose create never finished ([Spec-001 §Required Behavior](001-session-core.md#required-behavior)).
- `EventsReadAfterSequence` must read authoritative events after a known sequence position.
- `ProjectionRebuild` must be idempotent.
- `RuntimeBindingRead` must expose the data needed to attempt session adoption or resume.
- **The dry run is `session.restore.preview`, and it answers before any undo happens.** It takes the undo's own request — the session, a `target` that is a message's stable identity or a snapshot's, never a numeric or provider position, and a `scope` — and changes nothing. Its answer carries the files the undo would put back and the lines across them, every file it would skip with its reason (§Fallback Behavior), the agents started after the point that would stop, the commands still running that the undo would stop, the ignored folders it will not put back, whether any command ran after the point, each command after the point that ran uncovered, named `ran while the service could not capture it`, and the paths another session working in the same folder also changed since the point. The screen draws it as a count — `Put back 3 files · 41 lines · 1 skipped` — each skipped file and its reason in the count's hover title; when it finds no file to put back, the screen draws no count. No undo runs without one.
- **A checkpoint holds one copy per content version of a file, and a file created since the checkpoint is recorded as new.** The dry run names such a file as one the undo will remove, and the undo removes it, so the working folder after an undo holds what it held at that point and nothing the agent added since.
- **The undo is `session.restore`, in one of its scopes, addressed by a message or by a snapshot**: `conversationAndFiles` (`Undo`, and `Restore conversation and files` in the rewind menu), `conversation` and `files`; [Spec-003 §Interfaces And Contracts](./003-queue-steer-pause-resume.md#interfaces-and-contracts) owns its request and its result. The conversation cut is the bound provider's own rewind verb — neither of which touches a file ([Spec-003 §Driver-Level Rollback Mechanics](./003-queue-steer-pause-resume.md#driver-level-rollback-mechanics)) — and the files are always the file checkpoint store of §Required Behavior — a different thing from this spec's write-ahead-log checkpointing, which is about the local store's own durability — on every provider, so the two halves are never confused for one another. An undo aimed at a snapshot reads from this same store: each snapshot is a checkpoint ([Spec-008 §Turn-Boundary Snapshots](./008-worktree-lifecycle-and-execution-modes.md#turn-boundary-snapshots)), and the undo returns to the point that checkpoint stands at, just before its prompt; `session.snapshot.list` lists a session's snapshots from its file checkpoint store, one per prompt that started a turn, in one database read per inspector open. An undo that would stop agents or commands started after its target asks first, on the terms [Spec-003 §Required Behavior](./003-queue-steer-pause-resume.md#required-behavior) sets out, which owns that question for every undo and for the pencil's resend alike; it stops those commands, takes their after-captures, and then restores. A project fork's files come from this same store: the new worktree is cut at the current commit and its files put back to the moment of the fork's anchor message. The pencil's edited words are kept under the resend's key until the resend is accepted, so a crash between the cut and the send loses nothing.
- **An undo reports what it did as one row.** Every outcome is one stored event, `session.restore.completed`, carrying what applied and the cause of what did not; `agent.run.rolledBack` records the conversation cut alone. When every part asked for applied, the row reads `Restored to before <the message's first words>`, `Restored to <snapshot name>`, or `Files restored to before <…>` for files alone, a message of files alone reading what it carries (`Restored to before attached image`). When part applied, the row names the part that did and the part that did not with its cause — `Restored to before <…> · files not restored · <cause>` or `Files restored to before <…> · conversation not restored · <cause>` (`Restored to <snapshot name>` and `Files restored to <snapshot name>` for a snapshot). When nothing applied, it reads `Undo failed · <cause>`, and the conversation and the files are as they were. The turns after the point stay in the transcript marked superseded only when the conversation went back ([Spec-011 §Required Behavior](./011-transcript-and-reasoning.md#required-behavior)); the cause is the daemon's own, in words.
- **Recovery after a restart:** `agent.run.recovery.resolve {runId, choice: keepProvider | undoToAgreed | continueProvider | handOver}` carries the person's answer to §Fallback Behavior's question, which is recorded as `agent.run.recovery.requested {sessionId, runId, provider, question}`, and the answer is recorded as `agent.run.recovery.resolved`; a read-only surplus added with no question is recorded as `agent.run.recoverySteps.added {count, provider}`, and the steps the provider's record lacks as `agent.run.recoverySteps.unseen {sessionId, runId, provider, fromSequence}`.
- See [API Payload Contracts](../architecture/contracts/api-payload-contracts.md) for typed request/response schemas.
- See [Error Contracts](../architecture/contracts/error-contracts.md) for error response schemas and error codes.

## Idempotency Protocol

A side-effecting tool call must not execute twice, and a restart re-executes none. The daemon records each through a **command receipt**: the receipt is recorded and claimed in one SQLite transaction before the call is sent, and its end is written once, in a later transaction. A tool call is uniquely identified by `command_id`.

### Two-Phase Receipt Commit

```sql
-- Before the call: record and claim (one transaction)
BEGIN;
  INSERT INTO command_receipts
    (id, command_id, run_id, status, created_at)
    VALUES (?, ?, ?, 'accepted', now());
  UPDATE command_receipts
    SET started_at = now()
    WHERE id = ?;
COMMIT;
-- side-effecting tool call happens here, outside any DB transaction

-- The end (one transaction)
BEGIN;
  UPDATE command_receipts
    SET status = ?, completed_at = now()
    WHERE id = ? AND started_at IS NOT NULL AND completed_at IS NULL;
  -- status ∈ {'completed','failed','unknown'}
COMMIT;
```

`command_id` is unique, so a second record of the same command fails its transaction and the call is not sent. The end's `WHERE` writes it once: inline when the call returns, at the hand-off of a call moved to the background, or at its session's close, whichever comes first.

### In-Flight Receipts After A Restart

A receipt that was claimed but never ended — `started_at IS NOT NULL AND completed_at IS NULL` — is an in-flight receipt.

The in-flight-receipt sweep runs **only at daemon startup**, per [§Default Behavior](#default-behavior) ("Recovery runs automatically at every daemon start"). While the daemon is running, an in-flight receipt is a call still under way, and nothing else claims it.

A stop the person asked for writes a **stop intent** beside the last-run record before work in flight ends; a crash or a system stop leaves none, and the next start recovers as after a crash. The start after a stop intent adopts and resumes no run: each run the stop cut reads `interrupted` by `daemonStop` until its next send, a queued run that never started reads `stopped` by `daemonStop` with no reason line, and the sweep cancels each task it resumes. Under the person's Stop each lead message still waiting for a run the Stop settles goes back into the session's draft whole, unsent, and is never sent again on its own: its words, files, skill picks, turn speed and repository; a helper's message, a review or a plan message, which no composer holds, ends `Not delivered` with `Retry` and `Edit`. Where the held draft and a returned message both name a turn speed or a repository, the held draft's own stands; a returned message's fills a draft that names none, the first returned in queue order where several do. Under a stop intent the start asks each run's driver which waiting messages the provider already took, so a message the provider took never goes back to the draft. A restart or a crash keeps the waiting messages, and the queue sends them once the session is restored. The intent covers the whole service, or names only the sessions a start has yet to settle so, and every session it does not name resumes as after a crash. Each named session's name is dropped once that session is settled and before it takes runs, and also when the session is purged, or continued from its last good point, whose runs then end by `daemonStop`; a second Stop makes the intent whole again, and the last name dropped removes it. A restore whose intent cannot be written is refused, while a Stop goes on without it.

The sweep re-executes no command. A receipt that persisted a durable MCP **task handle** — which the daemon's one MCP client writes to the receipt before anything else — resumes, for a server reached at an address, by polling `tasks/get` to a terminal status and reading the recorded outcome (`tasks/result` on a 2025-11-25 server, the result `tasks/get` carries on a 2026-07-28 one): never re-executed, its real recorded outcome delivered once. A server that stops answering is polled on; a server removed from the configuration, or whose endpoint changed, leaves the receipt waiting with nothing sent until a server of that name and endpoint joins the session again, and its outcome is unknown only at the session's close. A task found waiting on input is asked again on a 2026-07-28 server, whose `tasks/get` carries each input request, its stored questions withdrawn and each asked fresh under a new id; on a 2025-11-25 server, whose questions arrive only on a held `tasks/result`, it is canceled, and the person is asked again only when the server asks on its own. Under a stop intent every resumed task is canceled first, `tasks/cancel` on a live connection and its recorded end reached; a task at an address with no live connection stays in flight with its stop owed, and `tasks/cancel` goes on the session's connection to that server once it is published again, so the sweep never ends a task unknown only because no connection is live. Every other in-flight receipt ends with its outcome unknown and is never run again, and its run goes on, told the outcome is unknown, its row reading `Service restarted`, or `Service stopped` under a stop intent: a receipt with no task handle, a task on a stdio server, which ends with the daemon, a purged or expired task, and a canceled one.

### References

- [Local SQLite Schema § Command Receipts](../architecture/schemas/local-sqlite-schema.md) — `command_receipts` table, its claim and its end

## Writer Concurrency

All writes to the local SQLite event log pass through a **single writer thread** of the service. One writer is a platform requirement as much as a choice: a `rusqlite` `Connection` is `Send` but not `Sync`, so one connection cannot be shared across threads, and one writer keeps every batch in order. Readers borrow from one bounded pool of read-only connections shared by every reading service, its size set by measurement; only the writer thread holds a connection opened in read-write mode.

The per-session append lock orders a session's writes and nothing more: a write queued under it may not have committed when the next holder reads, so every read that decides a write goes inside that write as a guarded statement, whose row count refuses the whole write when the state it read has moved.

### Driver Pin

V1 pins **`rusqlite` 0.40.2** exact, with its `bundled` feature, as the local SQLite driver. The bundled build compiles SQLite **3.53.2** from `libsqlite3-sys` 0.38.2, the newest bundled release, into the service, so no system SQLite and no separate library is loaded. `libsqlite3-sys`, at `rusqlite`'s version, is also a direct dependency of the daemon, because the `database shell` mode's vendored `shell.c` must be the same SQLite release (the daemon's `build.rs` checks its `SQLITE_SOURCE_ID`), so the driver and the vendored shell move together in one change. The bundled build sets neither `SQLITE_DEFAULT_SYNCHRONOUS` nor `SQLITE_DEFAULT_WAL_SYNCHRONOUS`, so both default to FULL.

**Upgrade policy.** The pin is exact, so nothing is auto-applied; any move off `rusqlite` 0.40.2 — patch, minor, or major — must be explicitly re-evaluated against the pragma overrides in §Pragmas and the backup's atomicity contract in §Backup Policy before the pin moves. Since V1's durability posture depends on `synchronous = FULL` and on the backup's fsync behavior, a bump that changed either behavior would be invisible without this gate. **§Pragmas, read back at every open:** after the statements the service reads back exactly `journal_mode = wal`, `synchronous = 2`, `checkpoint_fullfsync = 1`, `foreign_keys = 1`, `busy_timeout = 5000`, `secure_delete = 1`, which also catches a `LIBSQLITE3_FLAGS` override that changed a compiled default. **§Backup Policy, held by a test:** a write made through the writer while a backup is in flight lands, and the copy passes `PRAGMA integrity_check`. The backup API's documentation does not say whether the destination or its parent directory is fsynced, so the four-step publish sequence and the single-runner lock below stand.

### Pragmas

The writer thread sets the following pragmas on first connection:

```sql
PRAGMA busy_timeout = 5000;     -- first, so a second daemon opening the same fresh file
                                -- waits out the first one's switch to WAL rather than
                                -- failing busy
PRAGMA journal_mode = WAL;      -- concurrent readers during writes
PRAGMA synchronous = FULL;      -- set and read back for chain-of-custody durability
PRAGMA checkpoint_fullfsync = ON; -- on macOS a checkpoint syncs with the drive's full
                                  -- flush (F_FULLFSYNC); no effect elsewhere
PRAGMA foreign_keys = ON;
PRAGMA secure_delete = ON;      -- deleted content is overwritten with zeros, so a deleted
                                -- session leaves no readable freed page
PRAGMA cache_size = -2000;      -- on every connection, read-only ones included: SQLite's
                                -- own 2,000 KiB page cache
PRAGMA cell_size_check = ON;    -- on every connection: each b-tree page is checked as it is
                                -- first read from disk, so a damaged page fails the read
                                -- that meets it rather than spreading
PRAGMA trusted_schema = OFF;    -- on every connection; the schema calls only built-ins
PRAGMA optimize = 0x10012;      -- once at open, after the schema step, and daily from the
                                -- scheduler: every table weighed, each analyzed under
                                -- SQLite's temporary row limit
```

Every other pragma keeps SQLite's default: `temp_store` stays a file, so the `VACUUM` after `Delete old data` never copies the database into memory; `mmap_size` stays 0, so an I/O error never ends the service with a signal; `auto_vacuum` stays off, since `VACUUM` reclaims the space; `analysis_limit` stays unset, the optimize mask bounding each analysis itself; and `journal_size_limit` stays unset, since the truncating checkpoints after each backup and purge bound the log.

The writer creates the whole schema once in an empty database. It checks again under `BEGIN IMMEDIATE` so a concurrent start can reuse the tables the first writer created. A nonempty database without the session event log is left alone. Later opens use the existing database. SQLite reports errors encountered while opening the file or using its tables.

The `synchronous = FULL` setting is load-bearing: with it, every acknowledged write survives a crash of the application or of the operating system. On a power cut the database file stays intact, and at most the commits of the final moments before it are lost. The bundled build already defaults to FULL, but a `LIBSQLITE3_FLAGS` override at build time could change that default, so the service sets it and reads it back at open.

### Bounded Queue and Batched Transactions

The writer thread consumes events from a bounded in-memory queue. The queue cap is `10_000` events, and the writer commits whatever is queued when it is free, at most `50` events a batch, with no wait to fill one; writes that arrive during a commit form the next batch. A write someone is waiting on flushes its batch at once, with the writes queued before it: raising an ask's card, recording a person's answer to it, and recording a correction's one use, which the provider's ask waits on. Each batch runs under one `rusqlite` transaction, committed atomically when the batch's writes return and rolled back on an error. Each write in a batch runs in its own savepoint, so a refused write rolls back alone; a batch-level failure — a commit that fails, or SQLite ending the transaction itself — fails every write in the batch. A workflow tick's events are one write, never split across batches; a write carrying more events than the queue cap is refused.

### Backpressure

When the queue is at cap, the enqueuing call waits until the next batch commits; no event is dropped and the write path never returns a silent failure.

### Alerting

The queue checks its depth as each write is admitted and, the first time it reaches **80% of queue cap** (8_000 of 10_000), writes a `persistence_backpressure` warning to its service log, tagged by `session_id` (populated if the saturating event carries one) and `event_category`. Sustained backpressure on state-change events eventually surfaces as user-visible run-progression latency, so the alert fires well before queue exhaustion. It warns again only after the depth has fallen below 4_000, half its warning mark, as Netty's write buffer sets its low water mark at half its high one, so a queue hovering at the mark warns once rather than at every batch.

### References

- [rusqlite 0.40.2](https://docs.rs/rusqlite/0.40.2/rusqlite/) — the `bundled` feature, which compiles SQLite from `libsqlite3-sys` into the service, read 2026-10-13
- [rusqlite `Connection`](https://docs.rs/rusqlite/0.40.2/rusqlite/struct.Connection.html) — `Send` but not `Sync` (it holds its inner connection in a `RefCell`), the reason for the one writer thread, read 2026-10-13

## Clock Handling

Session events carry two timestamps: `occurred_at` (RFC 3339 wall-clock UTC) for display and audit export, and `monotonic_ns` (BIGINT nanoseconds from a monotonic source) for ordering within a single daemon's event log.

### Monotonic Source

`monotonic_ns` is the nanoseconds since the daemon's start on `std::time::Instant`, a monotonic clock that never goes backward and is not related to the time of day, so it is not subject to a wall-clock step.

**Semantics.** `monotonic_ns` is not a UNIX timestamp. Its zero point is unspecified and changes on every daemon restart. It serves exactly two purposes: (a) stable within-daemon event ordering when the wall clock jumps (NTP step, VM resume, a manual clock change by the person); (b) precise duration measurements between events produced by the same daemon process.

**Out-of-scope explicitly.** `monotonic_ns` is **not** a cross-daemon ordering primitive. See [data-architecture.md §Event-Sourcing Scope](../architecture/data-architecture.md#event-sourcing-scope) on why per-daemon `sequence` and `monotonic_ns` do not induce a total order across daemons. Hybrid Logical Clocks (HLC) are out-of-scope for V1 per [ADR-016](../decisions/016-shared-event-sourcing-scope.md): ordering is daemon-authoritative per user, with no shared event log to order against.

### Wall-Clock Format

`occurred_at` is an ISO 8601 / RFC 3339 string with millisecond precision and `Z` suffix: `YYYY-MM-DDTHH:mm:ss.sssZ`. The service writes it with `jiff`'s `Timestamp::strftime("%Y-%m-%dT%H:%M:%S%.3fZ")` in UTC, always three fractional digits, so text order holds, and it is unambiguous to any RFC 3339 parser ([datatracker.ietf.org/doc/html/rfc3339](https://datatracker.ietf.org/doc/html/rfc3339), fetched 2026-04-19). Per RFC 3339 §5.6 the grammar permits `Z` or numeric `±HH:MM`; this spec mandates uppercase `Z`.

### References

- [`std::time::Instant`](https://doc.rust-lang.org/std/time/struct.Instant.html) — the monotonic source of `monotonic_ns`
- [RFC 3339 §5.6](https://datatracker.ietf.org/doc/html/rfc3339) — wall-clock format grammar
- [ADR-016](../decisions/016-shared-event-sourcing-scope.md) — daemon-authoritative event ordering

## Backup Policy

Backups are the person's choice. `Back up automatically`, on Settings › Runtime, is off by default, and nothing is backed up until the person turns it on or presses `Back up now`; the switch and the folder are kept in the machine's settings file. While backups are on, the local store can be restored with at most 25 hours of staleness (§Restore SLO). The policy has these parts: the WAL checkpoint cadence, which runs whether backups are on or off; the daily backup and what it holds; retention; the folder; and the restore. Every background job here is a job on the service's one scheduler: each job registers with its cadence, its condition and its budget, two jobs never run at once, a job that cannot run under its condition waits for the next moment it can, and nothing the scheduler runs removes anything a person could see. A job never holds a timer: the jobs run one at a time on a task of their own, so a timer (a sleeping session's scheduled wake, a held search's expiry) runs at its moment however long a backup copies.

### WAL Checkpoint Cadence

The daemon runs WAL checkpoints under two triggers, both **PASSIVE mode**:

- **Page-driven (auto)** — SQLite's built-in autocheckpoint fires when the WAL reaches `1000` pages (the default for `PRAGMA wal_autocheckpoint` confirmed at [sqlite.org/pragma.html#pragma_wal_autocheckpoint](https://sqlite.org/pragma.html#pragma_wal_autocheckpoint), last-updated 2025-11-13, fetched 2026-04-22). Per the same page — _"All automatic checkpoints are PASSIVE."_
- **Time-driven (explicit)** — the daemon runs `PRAGMA wal_checkpoint(PASSIVE)` every 5 minutes, always, as a job on the service's one scheduler, run through the writer thread. PASSIVE is the only mode that, per [sqlite.org/wal.html](https://sqlite.org/wal.html) §3.2, _"does as much work as it can without interfering with other database connections"_ — it never invokes the busy-handler callback and does not block readers or writers. FULL, RESTART, and TRUNCATE each either block writers or contend with readers.

On backup completion the daemon runs a one-shot `PRAGMA wal_checkpoint(TRUNCATE)` to reclaim the WAL file's on-disk footprint. TRUNCATE is the only mode that truncates the log file to zero bytes (wal_checkpoint_v2.html). Running TRUNCATE opportunistically (tied to backup) keeps the steady-state cadence strictly PASSIVE and avoids stalling the writer under normal load. The purge deletes with `secure_delete` on and checkpoints with `TRUNCATE` once its transaction commits, so the zeroed pages reach the database file and the log keeps no earlier copy of them ([Spec-020 §Ordering And Atomicity](020-data-retention-export-and-deletion.md#ordering-and-atomicity)). After each `Delete old data`, a scheduler job repacks the file — `PRAGMA wal_checkpoint(TRUNCATE)`, then `VACUUM` — while no turn runs, its saving measured before and after.

### Daily Full Backup

While `Back up automatically` is on, the backup runs as a job on the service's scheduler: daily, at the first moment of the day with no turn running, or 25 hours after the last run at the latest, and again right after every `Delete old data`. `Back up now` (`daemon.backup.start`) runs it at once, whether the switch is on or off. A run never stops or delays work. A run whose copy steps have met a lock for ten minutes running ends `daemon.backup.failed` naming the lock. `Back up now` while a run is queued, or running and not yet copying, joins that run. A run that fails keeps the backups there are, Runtime reads `The last backup did not finish: <reason>`, and the next run tries again. The database is copied whole through the SQLite Online Backup API, `rusqlite`'s `backup` feature: the writer steps the copy on its own connection with `Backup::step` for a bounded page count between batches (`Busy` or `Locked` stepped again after the next batch or 250 ms, whichever comes first), and writes made while the copy lives go through the same connection, whose changes SQLite carries into the copy. Never `run_to_completion`, which sleeps the writer thread, and never a second connection, because SQLite restarts the copy at each write made through another connection; multi-connection concurrent writes are not permitted in V1.

**Atomicity.** The SQLite Online Backup API holds a shared lock on the source database during each step and an _"exclusive lock on the destination file"_ for the full duration ([sqlite.org/c3ref/backup_finish.html](https://sqlite.org/c3ref/backup_finish.html), fetched 2026-04-19). The backup API's documentation does not say whether the destination or the parent directory is fsynced. The daemon MUST therefore mandate the following publish sequence at the implementation layer:

1. Write to a same-filesystem staging path `<target>.tmp`.
2. `fsync()` the staging file descriptor.
3. `rename(<target>.tmp, <target>)` — atomic on a single filesystem per [`rename(2)`](https://man7.org/linux/man-pages/man2/rename.2.html).
4. `fsync()` the parent directory file descriptor — required for directory-entry durability per [`fsync(2)`](https://man7.org/linux/man-pages/man2/fsync.2.html): _"Calling `fsync()` does not necessarily ensure that the entry in the directory containing the file has also reached disk. For that an explicit `fsync()` on a file descriptor for the directory is also needed."_

One runner writes a backups folder at a time: a run holds an advisory lock (`File::try_lock`) on `<backups-dir>/backup.lock` for its whole length, so a second service writing the same folder finds it held and its run fails, never racing on the destination's exclusive lock. The lock goes with its holder, so a run a crash cut short leaves nothing that refuses the next one.

**What a backup holds.** What the person would lose with the disk: the service's database, copied online as above; the machine's settings file; each chat session's managed workspace; each kept session's file checkpoint copies; each kept session's conversation files in every account home it ran in, from each conversation folder the provider's driver names (on Claude Code `projects`, `file-history`, `tasks`, `uploads` and `dev-mods`; on Codex `sessions`); the agent memory folder, `~/.ai-sidekicks/agent-memory/`, the only copy of what every agent has learned, on every platform, which a restore puts back; and the artifact store, `~/.ai-sidekicks/artifacts/`, the chat file versions, attachments and plan records the database names, so a restored database names nothing the backup lacks. On a Windows computer with sessions in WSL 2 distributions ([ADR-039](../decisions/039-sessions-in-wsl-2-distributions.md)) it also holds each distribution's part: the account homes there, with their conversation files and Codex's rollouts and home, and the chat workspaces there. The daily run copies a distribution's part as a stream over its WSL server, and only when a session there changed since the last backup, which the service reads from its own event log, so a backup never starts a distribution with nothing new; the agent memory and the console's own agents and skills are on Windows and copied natively. A backup is a plain copy of these. It never holds a credential, a package cache, a diagnostic log, a project's own repository or its worktrees: the person's repository is backed up by its own remote. The database is copied whole each run; everything else is kept as one mirror, which records each place it copies as a path relative to the home folder, each run copying only the files whose size or modification time changed and removing the files of the sessions `Delete old data` removed. Beside each copy a manifest records the time, the app and service versions, the counts and the sizes, and on a Windows computer the distribution parts it holds, by distribution name. Budget: under 1 s of processor time per 256 MiB of store, counted on the job's own threads only: the writer thread around each copy step, the blocking thread the mirror runs on, and each poll of the job's async work, each read from the platforms crate's one reader of the calling thread's processor clock, so a turn running beside the backup is never charged to it. The database is copied whole, so the bytes budget is the mirror's: a run's mirror writes at most the bytes the day's sessions wrote, and the daily run is skipped when nothing was written to the store since the last copy.

**What the service reports.** `daemon.backup.read` returns the last run, the folder, the total size, each backup with its time, its size and the app version that wrote it; Runtime's line reads `Last backup today at 3:12 AM · 1.4 GB`, `No backup yet`, or the failed run's line. The events `daemon.backup.completed`, `daemon.backup.failed` and `daemon.backup.restored` land on the service's own session.

### Retention

Retention of the database copies follows a GFS-structured rolling window: **7 daily + 4 weekly**, for a steady-state maximum of 11 database copies plus any in-progress staging files and the single `backup.lock`. Daily copies older than 7 days are pruned; weekly copies (one per ISO week, promoted from that week's Monday daily, or from its earliest daily when the week holds no Monday one) older than 4 weeks are pruned. This is a project convention, not a named-in-literature retention standard — chosen to bracket the restore bound of §Restore SLO plus one week. The mirror is one copy, not a set of generations. A session removed by `Delete old data` leaves the mirror at the next run, which starts right after the delete, and stays only in database copies taken before the delete, until they age out, at most four weeks; while backups are on, the delete's confirm says so: `Backups taken before this delete keep these sessions for up to four weeks.`

Pruning runs as part of the daily backup workflow after the new backup succeeds; no stand-alone pruner process is needed.

### Filesystem Layout

**Where backups go.** Backups go to `<home>/.ai-sidekicks/backups` by default, or to a folder the person picks with `Choose…` beside `Back up to`, which changes it whether the switch is on or off. On Windows the store is on Windows, so the default is the Windows home's `.ai-sidekicks\backups`, beside it, and the backups outlive any WSL distribution, whose removal or reset deletes its disk with everything on it. A folder the person picks can be an external drive or a synced folder, which is how a backup leaves the machine: the service never uploads a backup itself. While the folder is on the service's own disk, Runtime says what that protects against: `Backups on this disk undo a bad update or a mistaken delete. Only a folder on another drive protects against losing the disk.`

**Each backup's folder.** Each backup is one folder inside the backups folder, holding its database copy as `daemon.db` with its manifest, `manifest.json`, beside it; the newest backup is the one whose manifest's `takenAt` is latest.

**Permissions.** The backups folder MUST be created with mode `0700` on POSIX (owner-only read/write/execute).

### Restore

`Restore…` lists the backups in the chosen folder, each with its time, its size and the app version that wrote it (`today at 3:12 AM · 1.4 GB · version 0.1.0`) and `Restore`. Restoring one stops the service — the in-place confirm names the work that stops, as `Stop` does: `Restore the backup from today at 3:12 AM? Work in flight stops, and nothing new starts until the service is running again from that backup.` under `Cancel` and `Restore`, settling with `The background service is restarting from that backup.` — replaces the service's database, settings file, chat workspaces, checkpoint copies, conversation files and agent memory folder with the backup's, and starts the service again. The service cannot replace its own store while it runs, so the app's main process performs the restore (`daemon.requestRestore(backupId)`) by running the daemon program's offline restore, which takes the data-folder lock while the service is stopped. `sidekicks data restore <backup>` runs the same restore on a machine with no app, refused while the service holds the data folder. Either way, the `database restore` mode writes `daemon.backup.restored` on the service's own session into the restored database before the service starts, so one writer records every restore and Runtime's line settles from that event.

A restore checks the staged database with SQLite and checks every place it will write before it replaces anything, and when one cannot be written it fails whole with nothing replaced. Restoring on the machine that wrote it needs nothing more. A restore on another computer reads the backup directly, resolving each mirrored place against that computer's home folder, and rewrites the old home folder's prefix to the new home's in every path the restored data stores, so every session opens; the person then signs in to providers and links devices again.

On a Windows computer with sessions in WSL 2 distributions, a restore writes each distribution's part back through that distribution's WSL server, starting it. A part whose distribution is not on this computer is kept in the backup and named in the result line, `Restored, except 3 sessions in Debian, which is not on this computer.`, from `daemon.backup.restored`'s `keptDistributionParts`, one `{distro, sessionCount}` per part kept. Every stored path keeps its own place's form and no session changes place; only a home folder's prefix is rewritten, within that form, where the home differs. A restored session whose conversation file is newer than its database copy resumes through §Fallback Behavior's rule for a diverged record; one whose conversation file is missing continues the way a provider switch does, with the hand-over brief.

### Restore SLO

While backups are on, data staleness on restore is bounded at **≤ 25 hours**: a run starts at the first moment of the day with no turn running, or 25 hours after the last run at the latest, so the worst case is a loss just before the next run. Faster RPO is available via WAL replay from the most recent checkpoint (bounded at ≤ 5 minutes by the time-driven cadence) when the on-disk WAL is salvageable; the 25-hour bound governs the case where the filesystem is lost. With backups off there is no copy to restore from, and Runtime's line reads `No backup yet`.

### References

- [sqlite.org/backup.html](https://sqlite.org/backup.html) — Online Backup API semantics
- [sqlite.org/c3ref/backup_finish.html](https://sqlite.org/c3ref/backup_finish.html) — destination-side exclusive lock
- [sqlite.org/c3ref/wal_checkpoint_v2.html](https://sqlite.org/c3ref/wal_checkpoint_v2.html) — checkpoint mode semantics (PASSIVE / FULL / RESTART / TRUNCATE)
- [sqlite.org/pragma.html#pragma_wal_autocheckpoint](https://sqlite.org/pragma.html#pragma_wal_autocheckpoint) — 1000-page default (last-updated 2025-11-13)
- [`fsync(2)`](https://man7.org/linux/man-pages/man2/fsync.2.html) — parent-directory fsync requirement
- [`rename(2)`](https://man7.org/linux/man-pages/man2/rename.2.html) — same-filesystem atomicity
- [Local Persistence Repair And Restore §Backup Constraints](../operations/local-persistence-repair-and-restore.md#backup-constraints) — what a backup holds and how to restore one

## State And Data Implications

- Local canonical event data and command receipts are the basis for rebuilds and idempotency.
- Shared control-plane data remains separate from local execution truth.
- Recovery outcomes must be surfaced into canonical event history and operational telemetry.
- A session's file checkpoint copies and its capture folder live with that session outside any checkout and grow no table; they are retained when the session is archived, held in every backup, and deleted with the session when it is purged, the capture folder with the refs and objects it holds. A workflow run's capture folder is kept while the run's record exists.
- A chat's managed workspace — the git-initialized folder the daemon creates in the same step as the chat, at `<home>/.ai-sidekicks/workspaces/<session-id>`, registered as a mount with a managed origin, the session record's `shape` reading `chat` — is the chat's checkout. It is deleted whole when its session is purged, kept while the session is archived, skipped by the worktree sweep, and held in every backup.
- `Delete old data` is the only deletion of sessions besides `Delete session` on a session whose history is damaged or whose create never finished, both whole sessions at a time; it moves a transcript's earliest cursor only for the sessions it removes, and a kept session keeps its data until it is deleted. Nothing the service runs on its own removes anything a person could see.

## Example Flows

- `Example: The daemon restarts while a run waits on an approval. The startup rebuild recreates the session projection and the approval record from the event log, and the run keeps waiting with its card open; the session is not opened and no process is spawned for it until the person answers, and the answer opens it.`
- `Example: A provider session cannot be resumed. The daemon records a recovery failure outcome, transitions the run to failed with `providerFailure`detail and the`recoveryNeeded` condition, and leaves the run visible to the person for intervention.`

## Implementation Notes

- Recovery is a first-class product behavior, not only a repair tool someone runs by hand.
- SQLite durability settings are part of the correctness contract for local execution.
- Projection rebuild logic should be testable in isolation from live provider transports.

## Pitfalls To Avoid

- Treating client cache as sufficient for recovery
- Silently dropping in-flight run state after restart
- Using one undifferentiated store for both local execution and shared control-plane truth

## Acceptance Criteria

- [ ] A restart of the machine's daemon can rebuild session projections and approval records, restore pending queue state, and keep every run that waits on an approval or a question waiting, with its card or question open, until the person answers.
- [ ] Local mutable work is blocked when canonical local persistence is unavailable.
- [ ] Recovery failure is visible and auditable rather than silent.
- [ ] A session with a damaged event opens at its last good point with the damaged rows still stored, `Continue from here` lets it take new work, and every other session takes writes throughout.
- [ ] An undo puts back every file its dry run named, what an agent's edit tools and what its shell commands wrote alike, on every provider; names every file it skipped with the reason; and still finds its checkpoints after a daemon restart.
- [ ] No capture writes an object or a ref into the person's `.git`, and an undo in a folder two sessions share puts back only its own session's changes.
- [ ] After a restart, a provider record ahead by steps that only read is added with its row and the session continues; any other mismatch, a part whose content cannot be read included, halts on one question with its named choices.
- [ ] With `Back up automatically` off, nothing is backed up; a backup holds no credential, and a restore on another computer reads it directly, after which the person signs in to providers and links devices again.

## Snapshot Compaction

- Correctness never depends on snapshot compaction, and no compaction has to run on a schedule.

## References

- [Data Architecture](../architecture/data-architecture.md)
- [Observability Architecture](../architecture/observability-architecture.md)
- [Session Event Taxonomy And Audit Log](../specs/005-session-event-taxonomy-and-audit-log.md)
