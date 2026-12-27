# Session Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-001 — Session Core

```ts
// SessionCreate
interface SessionCreateRequest {
  // A UUID. A create retried with a key the daemon already recorded answers the session that key made, as it stands now, and makes nothing.
  clientIdempotencyKey: string;
  // Where the new session works, bound in this same call, so no session exists unbound and its shape is known from its first record.
  binding: SessionBinding;
  // Without a definition, supply a complete SessionLead. The daemon chooses the current account. With a definition, supply only the settings to change in its selected binding.
  lead?: SessionLead | AgentBindingOverrides;
  // A fresh draft with no picked or remembered model can let the provider select it. Its modelId is then a preview. Omit largerWindow and leadDefinitionId.
  // A chosen effort or speed still applies to the provider's selection.
  useProviderModel?: true;
  // A draft can choose either control. Activation takes each missing value from the provider. The service records these choices with the key while the project is still cloning.
  permissionLevel?: PermissionLevel;
  sessionMode?: SessionMode;
  // The saved definition this session's LEAD runs under: a request that spells its axes out in full names none, and one naming a definition need not respell the axes the definition supplies. It is how
  // Try it starts a scratch session led by the definition under test, and it is the same daemon path a
  // workflow node and the cross-provider bridge already need — not a choose-your-lead surface. What it
  // resolved to comes back as the reply's `resolvedConfiguration` (`AgentResolvedConfiguration`, agent-definition-payloads.md §Plan-024).
  leadDefinitionId?: AgentDefinitionId;
  // A Try-it scratch session for the definition `leadDefinitionId` names. It requires that member and a `chat` binding, so it has no repo. The daemon keeps at most one open scratch session per definition,
  // so a request for a definition that already has one returns that session instead of a second; the session stays in the sessions list, named, until the person closes it.
  scratch?: true;
  // `New session in group`: the new session is filed in this group of its project. Only with a `project` binding naming the group's project.
  groupId?: SessionGroupId;
}

// A chat names nothing more: the daemon makes the chat's managed workspace inside the create and
// registers it as a mount whose managed origin names this one chat. A project names the project and
// where the session works in it — the project's own checkout (`boundRoot`) or a worktree of its own
// (`provisionedWorktree`) — and the daemon binds the session to the project's attached mount and
// checks, in the same step, that the picked root belongs to the project, the check `workspace.bind`
// makes when a chat converts. A mount belongs to the machine, not to one session, so every project
// session binds to the project's one mount.
type SessionBinding =
  | { kind: "chat" }
  | { kind: "project"; projectId: ProjectId; executionMode: ExecutionMode };
type SessionLead = Omit<AgentProviderBinding, "providerAccountId">;
// Before changing a draft's settings after a lost reply, look up the original key. The lookup
// waits for a concurrent create on this key and never starts or resumes provisioning.
interface SessionCreateReadRequest {
  clientIdempotencyKey: string;
}

interface SessionCreateReadResponse {
  session: SessionCreateResponse | null;
}

interface SessionCreateResponse {
  sessionId: SessionId;
  shape: SessionShape;
  state: SessionState;
  // Where it runs, written at its creation and never changed; absent on macOS and Linux.
  place?: Place;
  // True for a lookup or a create that found this session under the key.
  isReplay: boolean;
  executionMode: ExecutionMode;
  agentId: AgentId;
  // The current lead binding. An unpinned account follows the provider's current account.
  lead: AgentProviderBinding;
  // The current lead uses the preview or the model the provider chose when it opened.
  // A successful model pick clears this even when the name matches the preview.
  useProviderModel?: true;
  // These are the stored controls at the time of this reply. Only an active session can run.
  permissionLevel: PermissionLevel;
  sessionMode: SessionMode;
  // Present iff the request carried `leadDefinitionId`: the echo lets a caller render what it actually
  // got instead of re-reading the registry and assuming it has not moved (agent-definition-payloads.md §Plan-024).
  resolvedConfiguration?: AgentResolvedConfiguration;
}

// session.created (Spec-005 §Session Lifecycle) creates the session and its only main agent,
// including its AgentListEntry for agent.subscribe. Replay reads shape, fork and scratch here.
interface SessionCreatedPayload {
  sessionId: SessionId;
  shape: SessionShape;
  mainAgent: AgentListEntry; // the agent as `agent.subscribe` describes it, one shape for one live agent
  // Only a fork records a parent session and the cursor of the message it forked at.
  parent?: { sessionId: SessionId; anchorCursor: EventCursor };
  // Present exactly on a Try-it scratch session (`scratch` on SessionCreateRequest).
  scratchForDefinitionId?: AgentDefinitionId;
  actor?: DeviceId; // the device of the connection that created it
  // Fixed for life on Windows ("windows" or { distro: string }), absent on macOS and Linux.
  place?: Place;
}

// SessionRead
interface SessionReadRequest {
  sessionId: SessionId;
}
interface SessionReadResponse {
  session: SessionRecord;
  // earliest precedes the oldest surviving row. Open transcript.read at latest, follow from
  // the newest row of that window and keep the device's last-read cursor on that device.
  transcriptCursors: { earliest: EventCursor; latest: EventCursor };
  // All active and waiting runs, including those started before the current window.
  liveRuns: Array<{
    runId: RunId;
    parentRunId?: RunId;
    state: RunState;
    runVersion: number;
    agentId: AgentId; // the agent the run was created for, as its `agent.run.queued` names it
    actor?: string; // who the run's first event naming anyone names, as a window's run facts say
    admittedProviderAccountId: ProviderAccountId; // the account its `agent.run.queued` admitted it under
    touchedAt: string; // ISO 8601: when the run's newest `runLifecycle` event occurred
    turnStartedAt?: string; // start of this turn
    pausedAt?: string; // when the current pause froze the clock
  }>;
  // Keep these events outside the window, in stream order, advancing by subject and kind.
  // For live runs keep the latest measured usage.contextWindow.updated (both counts, positive
  // window) and session.context.compacted. Also keep the newest compaction outside a run,
  // terminal.control.changed per shell and without one, session.created, agent.run.queued with
  // resolvedAgent, the newest worktree.created without restoredFrom for its setup card, and
  // each agent's newest agent.providerBinding.changed. An inherited switch describes the
  // copied history only. The fork opens with its own lead binding. Standing notices are
  // the latest build change until the next send and distinct provider warnings. Other notices
  // such as session.notice.posted {kind: "capturesLeftBehind", sessionId, path} are log rows.
  standingEvents: Array<{ cursor: EventCursor; event: EventEnvelope }>;
}

// SessionEventSubscribe
interface SessionEventSubscribeRequest {
  sessionId: SessionId;
  afterCursor?: EventCursor; // catch up from just after this position, then follow
  reportCatchUp?: true; // mark the batch through the head at reconnect
}
// After acknowledgment $/subscription/notify carries events by id. Clients can cancel with
// $/subscription/cancel. The daemon sends $/subscription/end with completed or refused and error.
type SubscriptionId = string & { readonly __brand: "SubscriptionId" }; // allocated by the daemon per subscription
interface SubscribeAcknowledgmentResponse {
  subscriptionId: SubscriptionId;
}
// Send a quiet stream's first change immediately. Batch the rest in cursor order, reading
// as the consumer can receive frames without blocking the writer. Past the lag threshold
// (Spec-006), send behind and take a session.read and transcript.read snapshot at latest.
// Keep the reader's place. A follower glides a short gap to the new end or lands directly
// for reduced motion or a gap larger than the viewport. Optional 32-bit code line colors
// never delay text. Replay computes them again. Files, diffs and history use highlight.read.
type SessionStreamFrame =
  | {
      // Only reportCatchUp marks the batch reaching the first read's head as caughtUp.
      // Only that batch may be empty (no visible events owed). Keep the cursor in that case.
      // Behind supersedes this delivery. Read the next count- and byte-bounded frame at once.
      kind: "changes" | "caughtUp";
      // The transcript.read fold stamps run events with turn, epoch and supersession.
      // agent.run.rolledBack supersedes held rows above the lowest cut at their epoch or later.
      // Child runs carry their summary as of this event. Pieces name the first event and UTF-8
      // byte offset, text (size above the inline cap) and block starts or cut failure.
      // endedRows finishes blocks at turn end or rollback. Tool completions arrive whole once.
      // Read patches separately through transcript.patch.list.
      changes: Array<{
        cursor: EventCursor;
        event: EventEnvelope;
        skippedBefore?: number; // omitted task-list events before this delivered change
        runStamp?: TranscriptRunStamp;
        piece?: {
          rowId: string;
          offset: number;
          content: TranscriptRowContent;
          blockStarts?: Uint8Array;
          blockCutFailure?: BlockCutFailure;
        };
        childRunSummary?: ChildRunSummary;
        endedRows?: Array<{
          rowId: string;
          blockStarts?: Uint8Array;
          blockCutFailure?: BlockCutFailure;
        }>;
      }>;
    }
  // Resume from the log's head after the snapshot.
  | { kind: "behind"; headCursor: EventCursor };

// A session's shape, decided by its BINDING and carried as a stored discriminator — the `shape` column on
// the session's row — never a mode flag on a request and never guessed from a path prefix
// ([ADR-030](../../decisions/030-two-session-shapes.md)). A `chat` session is bound to a daemon-owned,
// git-initialized managed workspace, one per session, at `<home>/.ai-sidekicks/workspaces/<session-id>`,
// a path the daemon makes and never takes from a caller. The daemon creates it inside `session.create`
// (and inside `session.fork` for a chat, whose fork gets a workspace of its own) and registers it as a
// mount whose managed origin names that one chat. It is deleted whole when the session is purged, kept
// when the session is archived, and skipped by the archive sweep. A `project` session is bound to a repo
// the person attached, which is defined against that mount's origin rather than against a folder
// existing. Converting a chat to a project copies the workspace's files into the attached repo and moves
// the shape IN PLACE with the session's history kept, which is why the shape is a member of the session
// record and not an immutable creation argument.
type SessionShape = "chat" | "project";

// Shared projection types
interface SessionRecord {
  id: SessionId;
  state: SessionState;
  shape: SessionShape;
  place?: Place; // where it runs, written at its creation and never changed; absent on macOS and Linux
  // The session's own name. Absent means untitled, which is the ordinary state: a surface listing an
  // untitled session shows its first message rather than a generated title, so no default is
  // materialized here.
  name?: string;
  // Whether the person muted this session's notifications (`session.mute` below). The same fact rides each
  // `session.subscribe` entry.
  muted: boolean;
  // The session's own tags, ordered ignoring case: the chips on the inspector's Identity `Tags` line.
  tags: string[];
  // The working-folder move a run boundary will apply, the folder it moves to, or null when none is
  // pending (`session.workingFolder.update` below); each change to it appends
  // `session.pendingWorkingFolder.changed`, which carries the new value.
  pendingWorkingFolder: { path: string } | null;
  // The daemon-held composer store below: the whole unsent draft (empty when there is none) with its
  // revision, and the whole staged set, so every device opens the same half-written message. The
  // revision is what a save carries back as `expectedRevision`: 0 before any save, and one more at
  // each save and at each message a Stop or an interrupt puts back into it.
  heldDraft: HeldSessionDraft;
  attachments: SessionAttachmentSummary[];
  // This session's OWN bound on how many steps one turn may take, absent where the person set none —
  // in which case the machine's own Runtime value applies, and where that is unset the turn is
  // unbounded and each provider does what it does on its own. What the bound does and how each
  // provider realizes it is Spec-003 §The Step Bound On A Turn's; it is not a budget, and reaching
  // it interrupts the turn (agent.turn.interrupted with cause "stepLimit", its partial result kept),
  // and the run rests as agent.run.interrupted with trigger "stepLimit" until a send continues it.
  maxStepsPerTurn?: number;
  // Its level and mode as the controls read them at opening (a move arrives as notice `levelMoved`),
  // and the level and rule changes its process has yet to take (approval-payloads.md).
  permissionLevel: PermissionLevel;
  sessionMode: SessionMode;
  waitingChanges: SessionWaitingChange[];
  // The inboxes listening now, one per place, with the session's own place first when available.
  // The place is omitted on a computer without a WSL 2 distribution. The list is empty if no
  // inbox is listening. Each `{addresses}` frame on `session.context.subscribe` replaces it.
  addresses: SessionAddress[];
  createdAt: string;
  updatedAt: string;
}

// One inbox the daemon holds for a session, in one place; its address is in that place's own form.
interface SessionAddress {
  place?: Place;
  address: string;
}

// ---- Console session operations ----
// The verbs the session screen calls beside the three above. Payload owner: [Spec-001 §Interfaces And Contracts](../../specs/001-session-core.md#interfaces-and-contracts).

// SessionRename — session.rename. The name lives on the session record. `null` clears it, and the
// session's first-message title shows again, rather than writing an empty title, so a name is never
// the empty string. Renaming to the name the session already has writes nothing.
interface SessionRenameRequest {
  sessionId: SessionId;
  name: string | null;
}
interface SessionRenameResponse {
  sessionId: SessionId;
  name: string | null; // the name the session now holds; null when its first-message title shows
}

// SessionMaxStepsUpdate — session.maxSteps.update. Sets or clears THIS session's own bound on how
// many steps one turn may take. `null` clears the override and returns the session to the machine's
// own Runtime value; a number is a positive integer, and a number below 1 is refused. A session id
// the daemon does not hold is refused with `session.notFound` and nothing is appended. A change
// reaches the session's NEXT turn and never the turn in flight, which is why the reply echoes the
// stored override rather than any running turn's effective value. The machine-wide value is not
// written here — it belongs to the Runtime settings page (settings-payloads.md §Settings Surface
// Reads And Writes), so one number has one home on each side of the override.
interface SessionMaxStepsUpdateRequest {
  sessionId: SessionId;
  maxStepsPerTurn: number | null;
}
interface SessionMaxStepsUpdateResponse {
  sessionId: SessionId;
  maxStepsPerTurn?: number; // absent after a clear, the same shape the session record carries
}

// SessionSpendLimitUpdate / SessionTokensPerRunUpdate — session.spendLimit.update /
// session.tokensPerRun.update. Set or clear THIS session's own `Spend limit` and `Tokens per run`,
// which start at the Runtime settings page's values when the session is created. `null` is
// `Unlimited`, after which nothing stops or refuses on that limit. A spend limit is a non-negative
// integer of micro-dollars and a token limit a positive integer; anything else is refused, as is a
// session id the daemon does not hold (`session.notFound`), and nothing is appended. Saving a
// higher spend limit continues each run that limit interrupted on its own run id, and saving a
// higher token limit starts the next run of each agent that limit stopped, under the new number, as
// `Raise limit` does (Spec-014 §Budget Policies). Both answer with the budget state, served from
// the one budget-accountant accessor as the read is, so a reply and an immediately following
// `session.budget.read` carry the same figures.
interface SessionSpendLimitUpdateRequest {
  sessionId: SessionId;
  spendLimitUsdMicros: number | null;
}
interface SessionTokensPerRunUpdateRequest {
  sessionId: SessionId;
  tokensPerRun: number | null;
}

// SessionFork — session.fork. Mints a session of the SAME shape from a message anchor, carrying the
// transcript prefix up to and including that message with live timers settled and streams stopped
// in the copy, and carrying the parent's execution posture and tool set. A `project` fork lands on
// a new worktree cut off the parent's current one at its current commit, its files then put back
// to the moment of the anchor message from the file checkpoint store; a `chat` fork stays a
// chat, with a managed workspace of its own, and involves no worktree. Parentage is recorded on the
// forked session's OWN session-created record (`SessionCreatedPayload.parent`) and NOT as a second
// event: one read of the new session answers where it came from, and the parent's own history is
// untouched.
// The fork's `mainAgent` carries the parent main agent's `resolvedConfiguration`, its `accentHue`
// included, and every copied row keeps its payload unchanged. So the fork's own
// `session.created.mainAgent`, then the copied prefix's `agent.run.queued` rows with their
// `resolvedAgent`, admit every agent in the parent's join order, and a forked session keeps its
// agents' hues.
interface SessionForkRequest {
  sessionId: SessionId;
  // The anchored message, addressed in the same cursor vocabulary session.event.subscribe and
  // transcript.read use. The fork carries every row up to and including this position.
  anchorCursor: EventCursor;
  // Absent leaves the fork untitled — the ordinary case, since the fork affordance asks for no name.
  name?: string;
  clientIdempotencyKey: string; // a UUID
}
// The minted session, of the parent's shape: a `project` fork names its new worktree, a `chat` fork has
// none.
type SessionForkResponse =
  | { sessionId: SessionId; shape: "project"; worktreeId: WorktreeId }
  | { sessionId: SessionId; shape: "chat" };

// SessionWorkingFolderUpdate — session.workingFolder.update. ONE call requesting the move of a
// session's working folder to `path`: the folder of any worktree git lists for the project's
// repository, one the person made with git included, or the repository's own checkout. An idle
// session moves at once — same session, same history, new directory, and the live provider process
// reconnects there. A request made mid-run never refuses: the pending intent is recorded ON THE
// SESSION ROW rather than queued, and applies at the run boundary. Re-targeting to the current
// directory IS the cancel, and a later request SUPERSEDES the pending one rather than queuing
// behind it, so a session holds at most one pending move. Removing a worktree clears every pending
// move pointing at it and sweeps the sessions standing in it back to the repo root.
interface SessionWorkingFolderUpdateRequest {
  sessionId: SessionId;
  path: string; // a folder `worktree.status.read` lists, or its `repoRoot.path`; at most FILE_PATH_MAX_LEN
}
interface SessionWorkingFolderUpdateResponse {
  sessionId: SessionId;
  // `applied` — the session moved now, either because it was idle or because the request
  // re-targeted the current directory and thereby cleared a pending move. `pending` — a run was
  // live and the intent is recorded for the boundary. `dropped` — the session moved to another
  // workspace before the move was made, so it was dropped. It answers the asking window alone;
  // every window draws the pending move from `pendingWorkingFolder` and the event below.
  disposition: "applied" | "pending" | "dropped";
  path: string;
}

// session.pendingWorkingFolder.changed payload. Appended in the same write as every change to the
// session's pending move: a request that leaves it pending or replaces it, the re-target that
// cancels it, the run boundary that applies or drops it, a tree followed to its new folder, and a
// worktree removal that clears it (beside that session's `session.sweptToCheckout`). A request
// that leaves the waiting folder as it is appends nothing. It carries the value `session.read`
// returns after the change, so the composer strip's `<current> → <target> when this run ends` and
// the switcher row's `switching when this run ends` follow one value on every window and device.
interface SessionPendingWorkingFolderChangedPayload {
  sessionId: SessionId;
  pendingWorkingFolder: { path: string } | null; // null when no move waits
  removedTreeMove?: { path: string }; // a move the run boundary dropped: its tree was deleted
}

// The daemon-held, SESSION-SCOPED composer store: the draft, its staged files, and the held review
// notes of gitflow-payloads.md §Plan-008. Daemon-held rather than window-held for one reason — a half-written
// message or review reaches the person's other devices, and Send needs no upload step because the
// file was already copied. Typed unsent text is NEVER written to renderer-local storage.

// The unsent draft, whole: its words and what rides with them, in the shapes
// `agent.queueItem.create` takes ([Run Control Payload Contracts](run-control-payloads.md)), so a
// draft sends again as it was. A draft the person saved and one a Stop or an interrupt's return to
// the draft put back read the same: a lead message taken back joins the draft whole, its words on
// their own line ahead of the held words, its files and skill picks after the held ones, and its
// turn speed and repository only where the held draft names none; a file or a skill pick both
// already hold is kept once, at its first place. `attachments` holds a returned message's files by
// artifact id: they stay the artifacts they are, never moved into the staged set, and go out as
// `agent.queueItem.create`'s `attachments` ids on the next send.
interface SessionDraftExtras {
  attachments?: ArtifactId[]; // the files, in staging order
  fileMentions?: string[]; // picked relative paths still present in the text, for display only
  skills?: { name: string; folderPath: string }[]; // the skills picked, in the order picked
  outputSpeedForTurn?: string; // the speed its turn alone runs at
  workspaceId?: WorkspaceId; // the repository the run its send starts binds to
}
interface SessionDraft {
  text: string; // empty when no words are typed
  extras: SessionDraftExtras; // `{}` when nothing rides with the words
}

// SessionDraftUpdate — session.draft.update. A save over a draft that changed since the client read
// it, another device's save or a message a Stop or an interrupt put back, is refused with
// `session.draft.revisionStale` and writes nothing; the client merges as `SessionDraftSubscribe`
// says and saves over the newer revision.
interface SessionDraftUpdateRequest {
  sessionId: SessionId;
  draft: SessionDraft; // the whole draft; an empty one, no words and no extras, clears it
  expectedRevision: number; // the held draft's `revision` the save was typed over
}
interface SessionDraftUpdateResponse {
  sessionId: SessionId;
  revision: number; // the draft's new revision
  updatedAt: string;
}

// SessionDraftSubscribe — session.draft.subscribe. Follows the session's draft outside its event
// log: the held draft with its revision at once, then again after each save and after each Stop's
// or interrupt's return to the draft commits, a slow reader sent only the newest; a wake that finds
// the revision already sent sends nothing, and nothing is written to the session's history. The
// composer keeps the text of the revision it last read or saved as its base; when a newer draft
// arrives, or a save is refused stale, it merges three ways — the base, its own text and the newer
// draft — so a returned message and the person's unsaved typing both survive, then saves over the
// newer revision. While its own save is in flight it applies no draft this sends but keeps the
// newest one, which may come before or after the save's reply. Once the save is taken it drops a
// kept draft whose revision equals the reply's, which is that save coming back, and merges a newer
// one; once the save is refused stale it merges against the kept draft, or the next one this sends
// when none has come yet, and saves again, never reading the draft a second time.
interface SessionDraftSubscribeRequest {
  sessionId: SessionId;
}
interface HeldSessionDraft {
  draft: SessionDraft;
  revision: number; // 0 before any draft was held
}

// SessionAttachmentAdd — session.attachment.add. Staging COPIES each file to the daemon and keeps
// the copy OUTSIDE the checkout, so a staged file survives a working-folder move and never appears
// in a diff. Several items at a time, at least one; a file item is a file, never a folder. The
// renderer holds only the `FilePathRef` token the platform's own chooser, a drop or a paste gave it
// ([Preload Bridge Contract](preload-bridge-contract.md)), and main's relay turns the token into
// the `path` the daemon copies, so a path reaches the daemon only from the main process or the
// command line; a pasted picture is a file too, written by main to a temporary file whose token it
// mints. Each accepted item is validated by the Plan-011 ingest pipeline — a picture is stored as
// it came, and that copy is the only one kept, shown and sent — and is addressed by its
// `ArtifactId` from then on, so the original path is never read again, which is also why a pasted
// or dropped file stages through this same operation rather than a second one.
interface SessionAttachmentAddRequest {
  sessionId: SessionId;
  items: SessionAttachmentItem[];
}
// Replay an unanswered item's UUID for the same files and refusals, or no results if canceled.
// Each session retains active picks and the last 256 inactive picks. Retry a refusal with a new
// UUID and its part when given.
interface SessionResourcePart {
  index: number; // zero-based position in the server's original answer
  digest: string; // opaque SHA-256 identity of the selection and content
  sizeBytes: number;
}
type SessionAttachmentItem =
  | { kind: "file"; clientStagingId: string; path: string; fileName?: string }
  // Preview marks use `preview.mark.send` only (page-host-payloads.md §Page-Host Method Registry).
  // Treat content from `mcp.resource.list` as untrusted. Never use the URI as a path.
  | {
      kind: "mcpResource";
      clientStagingId: string;
      serverName: string;
      uri: string;
      origin?: McpConnectionOrigin; // keep the shared transport and registration on retries
      part?: SessionResourcePart; // retry just this content, refusing a changed result
    };
interface SessionAttachmentAddResponse {
  sessionId: SessionId;
  // The WHOLE staged set, so a client renders what the daemon holds instead of merging its own add.
  attachments: SessionAttachmentSummary[];
  // One artifact per file in item and resource content order. Replay returns the same IDs.
  staged: { clientStagingId: string; artifactId: ArtifactId }[];
  // The individual items or resource contents the daemon could not stage.
  refused: SessionAttachmentRefusal[];
}
// The strip shows a failed copy as `<name> was not attached · <cause>`.
interface SessionAttachmentRefusal {
  clientStagingId: string;
  name: string;
  part?: SessionResourcePart; // present for a refused content of a successful resource read
  cause:
    | {
        code: "session.attachment.refused";
        // The message already carries as many files as the provider takes; `limit` is that
        // number, which the refusal line names.
        reason: "countLimit";
        limit: number;
      }
    | {
        code: "session.attachment.refused";
        // folder: a folder was offered; providerTakesNoAttachments; cardWaiting: a card above the
        // composer waits on the person.
        reason: "folder" | "providerTakesNoAttachments" | "cardWaiting";
      }
    | {
        code: "session.attachment.refused";
        // The provider's own limit (a file larger than it takes) or its refusal of a picture.
        reason: "providerRefused";
        providerMessage: string; // the provider's own words, shown as given
      }
    | {
        code: "session.attachment.refused";
        // The copy to the daemon did not complete.
        reason: "copyFailed";
        detail: string; // the daemon's own cause, the text after `·` on the refusal line
      }
    // The free disk cannot hold the file even with nothing else being taken.
    | { code: "artifact.tooLarge"; availableBytes: number }
    // The file only waits on the files already being taken.
    | { code: "artifact.ingest.capacityExhausted" };
}
// The daemon reads type and size from the bytes and counts marks resolved on the held snapshot.
interface SessionAttachmentSummary {
  artifactId: ArtifactId;
  markCount?: number; // present only for a marked page, counting comments, boxes and strokes
  fileName: string;
  mimeType: string;
  sizeBytes: number;
}
type SessionAttachmentRemoveRequest =
  | { kind: "staged"; sessionId: SessionId; artifactId: ArtifactId }
  // Cancel just this pick, including any of its contents already copied.
  | { kind: "pending"; sessionId: SessionId; clientStagingId: string };
interface SessionAttachmentRemoveResponse {
  sessionId: SessionId;
  attachments: SessionAttachmentSummary[]; // the whole remaining set, the same reason as on add
}

// SessionMute / SessionUnmute — session.mute and session.unmute. Muting withholds this session's
// `Finished` and `Failed` notifications on every channel and every device — no banner, no web-address
// message, no email-digest line — and withdraws those of its banners still standing. `Waiting on you`, a
// workflow's Notify step, the bell's list and its count are untouched, so a mute never hides what waits
// on the person ([Plan-016](../../plans/016-notifications-and-attention-model.md#invariants) I-016-3).
// The daemon holds the mute, so every device sees it, and it has no timer. Muting a muted session appends
// nothing, and likewise unmuting an unmuted one.
// The request of every verb that acts on one session and takes nothing else: `session.archive`,
// `session.reactivate`, `session.close`, `session.pin`, `session.unpin`, `session.mute`,
// `session.unmute`, `session.restart`, `session.recovery.continue` and `session.recovery.delete`.
interface SessionTargetRequest {
  sessionId: SessionId;
}
// Each answers `EmptyPayload`, `{}`: the change is read from the event the verb appends, which
// every device folds. A verb that finds the session already in the state it asks for appends
// nothing and answers the same.

// SessionConvert — session.convert. Converts a chat to a project in place: attaches the repository
// at the typed `path`, copies the chat's files in, skipping each it cannot copy safely, keeps the
// managed workspace, and records `session.converted`. Each file's outcome is recorded as it lands,
// so a conversion that stopped part way (`session.conversion.incomplete`) resumes when a convert
// names the same folder, under any key: no file is copied twice, the counts are the whole
// conversion's, and that request's key takes the conversion over. A convert naming another folder
// is refused `session.conversion.refused`, reason `conversionUnfinished`. The path is read in the
// chat's own place: a Linux path in the chat's distribution, a drive path or its `/mnt/<drive>`
// form on Windows; a folder in another place is refused `session.conversion.refused`, reason
// `folderInAnotherPlace`, naming the chat's `place`, since a session's place never changes. A retry
// with the key of a finished conversion answers it and copies nothing. Files whose copies land just
// before the daemon stops, and so have no record yet, read as `repositoryHasFile` when the
// conversion resumes.
interface SessionConvertRequest {
  sessionId: SessionId;
  path: string; // the folder as typed, carried as data and checked before anything is copied
  clientIdempotencyKey: string; // UUID
}
interface SessionConvertResponse {
  copiedCount: number;
  skippedCount: number; // each skipped file, with its reason, is read through session.conversion.skippedFile.list
}
// session.converted payload (Spec-005 §Session Lifecycle).
interface SessionConvertedPayload extends SessionConvertResponse {
  sessionId: SessionId;
  repoMountId: RepoMountId;
}
type SessionConvertSkipReason =
  | "repositoryHasFile"
  | "repositoryPathNotAFolder"
  | "link"
  | "specialFile";
interface SessionConvertSkippedFile {
  path: string; // relative to the workspace
  reason: SessionConvertSkipReason;
}

// SessionConversionSkippedFileList — session.conversion.skippedFile.list. The files a conversion
// did not copy, a page at a time in the order of their path keys, every one on some page. A path
// key is the path's stable bytes compared byte by byte: on macOS and Linux the path's own bytes, on
// Windows its UTF-16 units as two little-endian bytes each, so the order follows no text collation
// and a client keeps it as given. A session never converted, or one that copied every file,
// answers an empty last page.
interface SessionConversionSkippedFileListRequest {
  sessionId: SessionId;
  afterCursor?: SessionConvertSkippedFileCursor; // opaque, the daemon's own: the previous page's nextCursor
  limit?: number; // files per page, at most SESSION_CONVERT_SKIPPED_FILE_PAGE_LIMIT_MAX (256), which is also the default
}
// A page's files also fit one frame (PAGE_MAX_BYTES, transcript-payloads.md §Plan-010).
type SessionConversionSkippedFileListResponse =
  | {
      files: SessionConvertSkippedFile[];
      hasMore: true;
      nextCursor: SessionConvertSkippedFileCursor;
    } // at least one file
  | { files: SessionConvertSkippedFile[]; hasMore: false };

// session.pinned / session.unpinned / session.muted / session.unmuted payloads (Spec-005 §Session
// Lifecycle). Pinned rows sit in the order they were pinned, and the session row's `muted_at` is rebuilt
// from these events and goes with the session.
interface SessionMarkChangePayload {
  sessionId: SessionId;
  at: string; // ISO 8601
}

// session.advisor.changed payload. A Claude Code session's advisor is its own: copied when the
// session is created from the app's pick where one is set, else from the `advisorModel` Claude
// Code's own settings resolve for the session's project, and none where neither sets one; held
// with its other provider settings, and changed only by `/advisor <model>` or `/advisor off` in
// that session, each change one event; a later change to the default never reaches it. Every
// Claude Code process started for the session reads it at launch.
interface SessionAdvisorChangedPayload {
  sessionId: SessionId;
  advisorModel: string | null; // the advisor's model; null when the advisor is off
  // The advisor Claude Code says it attaches after the change; null when none attaches, absent
  // where the build does not report it. The chip shows this one; a launch reads advisorModel.
  attachedAdvisorModel?: string | null;
  at: string; // ISO 8601
}

// session.outputStyle.changed payload. A Claude Code session's output style is its own, kept like
// its advisor: it runs on Claude Code's own style until `/output-style <style>` in that session
// changes it, each change one event. Every Claude Code process started for the session reads the
// newest at launch.
interface SessionOutputStyleChangedPayload {
  sessionId: SessionId;
  outputStyle: string; // the style's name, as Claude Code lists it
  at: string; // ISO 8601
}

// SessionSearch — session.search. One search over session titles, message text, tool calls, session
// group names and tags across every session the list holds, archived ones included, answering the
// palette's search box, with no cap on how many hits a person can reach: the answer comes a page at a
// time, every hit on some page. Results come grouped by session, each session by its best hit, in the
// index's ranked order. A session's hits stay on one page unless they alone overflow it; then that
// session fills the page and the next continues it under the same `sessionId`. The project, then
// session group, then session tree is the agents' `session_search` tool's alone.
interface SessionSearchRequest {
  query: string;
  // Opaque, the daemon's own. It continues the search its first page read, so a write between pages
  // neither repeats a hit nor drops one, except a hit whose row, group membership or session has
  // since gone or whose title, group name or tag was renamed so the words no longer match it. It is
  // refused `session.search.cursorUnresolvable` when it names no page or names a search the daemon
  // has let go (5 minutes unpaged, 30 minutes in all, or the least recently paged once more than 16
  // are held); the client then searches again.
  afterCursor?: SessionSearchCursor;
  limit?: number; // hits per page, at most SESSION_SEARCH_PAGE_LIMIT_MAX (256), which is also the default
}
// A page's groups also fit one frame (PAGE_MAX_BYTES, transcript-payloads.md §Plan-010).
type SessionSearchResponse =
  | { groups: SessionSearchGroup[]; hasMore: true; nextCursor: SessionSearchCursor } // at least one group
  | { groups: SessionSearchGroup[]; hasMore: false };
interface SessionSearchGroup {
  sessionId: SessionId;
  name?: string; // absent for an untitled session, as on the session record
  hits: SessionSearchHit[]; // at least one
}
interface SessionSearchHit {
  // The message the hit sits in, in the cursor vocabulary `transcript.read` uses, so pressing the
  // hit lands the transcript on that message and loads whatever history that takes.
  cursor: EventCursor;
  line: string; // the line the match sits in
  // At least one, in UTF-16 code units of `line`; they run in order, never overlap, and sit inside it.
  matchRanges: SearchMatchRange[];
}
// A matched stretch of `line`, in UTF-16 code units: `start` inclusive, `end` exclusive and after `start`.
interface SearchMatchRange {
  start: number;
  end: number;
}

// SessionFileSearch — session.file.search. Search the session folder or, before first send,
// the selected project's default checkout. The daemon ranks relative paths from Git or a walk
// and excludes every target outside the folder. Refuses session.notFound,
// session.workingFolder.missing, repoMount.notFound, repoMount.rootResolutionFailed,
// repoMount.outsideTrustEnvelope or workspace.rootUnavailable.
// query is the text after @, empty for every row, at most SESSION_SEARCH_QUERY_MAX_LEN.
type SessionFileSearchRequest =
  | { sessionId: SessionId; projectId?: never; query: string }
  | { projectId: ProjectId; sessionId?: never; query: string };
interface SessionFileSearchEntry {
  path: string;
  kind: "file" | "folder";
}
interface SessionFileSearchResponse {
  entries: SessionFileSearchEntry[];
  // Counts files including names that cannot be shown, logged once per search. Excludes
  // folders. The daemon checks that file rows fit this count since Ajv cannot count by kind.
  searchedFileCount: number;
}

// TranscriptSearch — transcript.search. Count matching rows strictly between the cursors,
// covering the whole session when both are absent. Continue from nextCursor as afterCursor
// for oldest first or beforeCursor for newest first. Reversed or equal bounds are refused.
interface TranscriptSearchRequest {
  sessionId: SessionId;
  query: string;
  numberLocale?: string; // the locale used for counts in this conversation
  order: "newestFirst" | "oldestFirst";
  afterCursor?: EventCursor;
  beforeCursor?: EventCursor;
  limit?: number; // at most TRANSCRIPT_READ_LIMIT_MAX (transcript-payloads.md §Plan-010)
}
// A continuing page carries at least one hit and the cursor to continue from. A page's hits also fit one
// frame (PAGE_MAX_BYTES, transcript-payloads.md §Plan-010).
type TranscriptSearchResponse =
  | { matchCount: number; hits: TranscriptSearchHit[]; hasMore: true; nextCursor: EventCursor }
  | { matchCount: number; hits: TranscriptSearchHit[]; hasMore: false };
interface TranscriptSearchHit {
  rowId: string;
  cursor: EventCursor; // the row's position, which a `transcript.read` around it loads from
  snippet: string; // the line the match sits in, at most TRANSCRIPT_SEARCH_TEXT_MAX_LEN (4096) code points
  // At least one, in UTF-16 code units of `snippet`; they run in order, never overlap, and sit inside it.
  matchRanges: SearchMatchRange[];
}

// SessionSubscribe — session.subscribe, live: the list, then each change. The opening list comes as
// the acknowledgment and then `page` changes, each fitting one message (PAGE_MAX_BYTES), before any
// other change; it is whole at the acknowledgment or page marked `isComplete`. A reader shows no
// part of it as the whole list.
interface SessionSubscribeResponse {
  subscriptionId: SubscriptionId;
  sessions: SessionListEntry[];
  chatCount: number; // the chats not archived, closed or awaiting purge, counted by the daemon
  isComplete: boolean;
}
type SessionListChange =
  | { kind: "page"; sessions: SessionListEntry[]; chatCount: number; isComplete: boolean } // at least one entry
  | { kind: "upsert"; entry: SessionListEntry; chatCount: number }
  | { kind: "remove"; sessionId: SessionId; chatCount: number }; // only a purge removes one
// A project entry names its project, its branch and the group it sits in; a chat entry counts its
// documents, absent until the chat's artifact store counts them.
type SessionListEntry = (
  | {
      shape: "project";
      projectId: ProjectId;
      branch?: string;
      worktreeName?: string; // folder name of a linked worktree
      worktreeBase?: string; // branch the app originally cut the worktree from
      group?: { groupId: SessionGroupId; name: string };
    }
  | { shape: "chat"; documentCount?: number }
) & {
  sessionId: SessionId;
  name?: string; // absent while untitled; the row then shows firstMessagePreview
  firstMessagePreview?: string;
  state: SessionState;
  activity: "running" | "waiting" | "done" | "failed" | "idle";
  activityRenewedAt: string; // republished every 15 s while running or waiting; older than 45 s reads idle
  pinnedAt?: string;
  muted: boolean;
  exchange?: {
    peerSessionId: SessionId;
    peerName: string;
    messageCount: number;
    latestEventId: string;
  };
  // The newest event's time. A reasoning update (`agent.thinking.updated`), which arrives many
  // times within one turn, and the log's own maintenance events never move it.
  lastActivityAt: string;
  // When the session's current work started: present from its move to running from done, failed or
  // idle until it next reads one of those, unchanged across a waiting reading inside it; the row
  // counts its minutes from it.
  workStartedAt?: string;
};

// ---- Groups, links and tags: the person's half ----
// The person places, relates and labels sessions as the agents do through `session_group` and
// `session_update` (Spec-014), on the same service and the same tables
// ([Spec-001 §Groups, Links And Tags](../../specs/001-session-core.md#groups-links-and-tags)). Each
// verb answers `{}` where nothing else is named, and a client reads the change from the live
// `session.subscribe`.
type SessionGroupId = string & { readonly __brand: "SessionGroupId" }; // daemon-minted

// session.group.create — `New group…`: makes a session group in the session's project with this
// session in it, so no group is ever empty. A name another group of the project holds, ignoring
// case, is refused `session.group.nameTaken`; a chat sits in no group and is refused
// `session.group.refused`.
interface SessionGroupCreateRequest {
  sessionId: SessionId;
  name: string;
}
interface SessionGroupCreateResponse {
  groupId: SessionGroupId;
}
// session.group.move — `Move to group`, or a drag onto a group's row: moves the session into a
// group of its own project; `groupId` null takes it out among the project's loose sessions. A
// session is in at most one group, so a move into another group leaves the first; a group left with
// no session is removed.
interface SessionGroupMoveRequest {
  sessionId: SessionId;
  groupId: SessionGroupId | null;
}
// session.group.rename — `Rename group…`, or a double-click on the group's row. The same uniqueness
// as create, refused `session.group.nameTaken`.
interface SessionGroupRenameRequest {
  groupId: SessionGroupId;
  name: string;
}
// session.group.ungroup — `Ungroup`: its sessions go back loose; nothing is archived or closed.
interface SessionGroupUngroupRequest {
  groupId: SessionGroupId;
}

// session.relatedSession.subscribe — the inspector's `Related` section: the sessions linked to this
// one, highest relevance first, read from the ranked list stored under the session's id. Live: the
// whole list again each time a link it depends on is re-scored.
interface SessionRelatedSessionSubscribeRequest {
  sessionId: SessionId;
}
interface SessionRelatedListUpdate {
  sessionId: SessionId;
  related: Array<{
    sessionId: SessionId;
    name?: string; // absent for an untitled session
    // The strongest link's kind, which the row reads in words (`started by planner`,
    // `copy of builder`, `12 messages with review-bot`, `related to stripe-webhook (billing)`).
    kind: "started" | "copiedFrom" | "messaged" | "asked" | "mentioned" | "related";
    // True where this session is the link's source: it started, copied, messaged, asked or
    // mentioned the other, so the row reads `started planner` rather than `started by planner`.
    sessionIsSource: boolean;
    messageCount?: number; // on `messaged`: how many messages the two traded
    // true when the pair carries a `related` link, which `Unlink` removes; the event links stay
    removable: boolean;
  }>;
}
// session.link.add — `Link a session…`, the session picked through the `@` session picker: adds a
// `related` link between the two sessions, by id, so a rename changes nothing.
// session.link.remove — `Unlink` on a `related` row. A link the daemon wrote from an event records
// what happened and is refused `session.link.notRemovable`.
interface SessionLinkRequest {
  sessionId: SessionId;
  targetSessionId: SessionId;
}

// session.tag.add / session.tag.remove — Identity chips. Tags fold case and nest with /.
// Empty levels or whitespace fail validation. Only an add can hit session.tag.limitReached.
interface SessionTagRequest {
  sessionId: SessionId;
  tag: string;
}
interface SessionTagListRequest {
  afterTag?: string; // Omit first, then pass the last tag of the previous page.
}
interface SessionTagListResponse {
  tags: string[]; // One spelling per case fold, ordered by fold, within the page budget.
  hasMore: boolean;
}
```

### Session Method-Name Registry

The inspector opts one hosted session into an incoming webhook with `sessionId`, a `source` label and one to sixteen distinct case-sensitive `events`. Each name and the label hold up to 64 characters. Only creation returns the bearer `token`. A list returns each `subscriptionId`, label, event selection and destination availability. Revoke with the session and subscription IDs. Each grant covers only the original conversation and account generation.

A local relay sends `POST /session-hooks/{subscriptionId}` on the shared loopback listener with `Authorization: Bearer <token>`, one `Idempotency-Key` of 1–128 visible ASCII characters without spaces and JSON containing `event`, plain-text `body` (up to 8,192 characters) and optional HTTPS `link` (up to 2,048 characters). Keep credentials out of the URL and body. HTTP 202 means queued, 200 an accepted retry and 409 a reused key with different content. The original event remains untrusted data. The sender has no session address, approval rights or reply route.

The console's `session.*` operations beyond the [Plan-005](../../plans/005-local-ipc-and-daemon-control.md) Phase 3 rows registered in local-ipc-payloads.md §JSON-RPC Method-Name Registry. Names follow the [wire-name grammar](./local-ipc-payloads.md#wire-name-grammar). These ride the **daemon JSON-RPC transport only**: a session's name, its working folder, its draft, its staged files and its mute are machine-local state the terminal-owning daemon is the record authority for, so no control-plane route sibling exists — the `repoMount.*` / `project.*` / `worktree.*` / `workspace.*` / `approval.*` posture. Method strings stay imperative and disjoint-by-form from the past-participle [Spec-005](../../specs/005-session-event-taxonomy-and-audit-log.md) durable event names (`session.renamed`, `session.goal.updated`, `session.muted`).

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `session.webhooks.list` | `query` | `SessionAddressedRequest` | `SessionWebhookListResponse` |
| `session.webhooks.create` | `mutation` | `SessionWebhookCreateRequest` | `SessionWebhookCreateResponse` |
| `session.webhooks.revoke` | `mutation` | `SessionWebhookRevokeRequest` | `SessionAcknowledgment` |
| `session.rename` | `mutation` | `SessionRenameRequest` | `SessionRenameResponse` |
| `session.fork` | `mutation` | `SessionForkRequest` | `SessionForkResponse` |
| `session.workingFolder.update` | `mutation` | `SessionWorkingFolderUpdateRequest` | `SessionWorkingFolderUpdateResponse` |
| `session.maxSteps.update` | `mutation` | `SessionMaxStepsUpdateRequest` | `SessionMaxStepsUpdateResponse` |
| `session.spendLimit.update` | `mutation` | `SessionSpendLimitUpdateRequest` | `SessionBudgetState` |
| `session.tokensPerRun.update` | `mutation` | `SessionTokensPerRunUpdateRequest` | `SessionBudgetState` |
| `session.draft.update` | `mutation` | `SessionDraftUpdateRequest` | `SessionDraftUpdateResponse` |
| `session.draft.subscribe` | `subscription` | `SessionDraftSubscribeRequest` | `HeldSessionDraft` (stream) |
| `session.attachment.add` | `mutation` | `SessionAttachmentAddRequest` | `SessionAttachmentAddResponse` |
| `session.attachment.remove` | `mutation` | `SessionAttachmentRemoveRequest` | `SessionAttachmentRemoveResponse` |
| `session.mute` | `mutation` | `SessionTargetRequest` | `EmptyPayload` |
| `session.unmute` | `mutation` | `SessionTargetRequest` | `EmptyPayload` |
| `session.convert` | `mutation` | `SessionConvertRequest` | `SessionConvertResponse` |
| `session.conversion.skippedFile.list` | `query` | `SessionConversionSkippedFileListRequest` | `SessionConversionSkippedFileListResponse` |
| `session.recovery.continue` | `mutation` | `SessionTargetRequest` | `EmptyPayload` |
| `session.recovery.delete` | `mutation` | `SessionTargetRequest` | `EmptyPayload` |
| `session.search` | `query` | `SessionSearchRequest` | `SessionSearchResponse` |
| `session.file.search` | `query` | `SessionFileSearchRequest` | `SessionFileSearchResponse` |
| `session.group.create` | `mutation` | `SessionGroupCreateRequest` | `SessionGroupCreateResponse` |
| `session.group.move` | `mutation` | `SessionGroupMoveRequest` | `EmptyPayload` |
| `session.group.rename` | `mutation` | `SessionGroupRenameRequest` | `EmptyPayload` |
| `session.group.ungroup` | `mutation` | `SessionGroupUngroupRequest` | `EmptyPayload` |
| `session.relatedSession.subscribe` | `subscription` | `SessionRelatedSessionSubscribeRequest` | `SessionRelatedListUpdate` (stream) |
| `session.link.add` | `mutation` | `SessionLinkRequest` | `EmptyPayload` |
| `session.link.remove` | `mutation` | `SessionLinkRequest` | `EmptyPayload` |
| `session.tag.add` | `mutation` | `SessionTagRequest` | `EmptyPayload` |
| `session.tag.remove` | `mutation` | `SessionTagRequest` | `EmptyPayload` |
| `session.tag.list` | `query` | `SessionTagListRequest` | `SessionTagListResponse` |

`session.recovery.continue` (`Continue from here`) acts only on a session whose history is damaged, and `session.recovery.delete` (`Delete session`) on one whose history is damaged or whose create never finished; their event and refusals are in [persistence-payloads.md §Plan-012](./persistence-payloads.md#plan-012--persistence-and-recovery).

`session.goal.update`, `session.goal.clear` and `session.goal.control` are registered in orchestration-payloads.md §Plan-013's method registry, where the goal's delivery contract lives, and are listed here only so the console's session surface reads whole in one place.

**Every search read goes over one index.** The palette's search box and a session's own find box are answered by ONE daemon search over session titles, message text, tool calls, session group names and tags, so the find box counts tool rows through it: `session.search`, the cross-session form, returns hits grouped by session, each hit carrying its own message anchor, in the index's own ranked order with no cap; `transcript.search`, the single-session form, pages that session's hits in either direction and counts matching rows inside the requested bounds, so the find box counts the whole session and loads the history a hit sits in only when the person steps to it. The single-session form includes reasoning and persisted system messages. Before counting and paging, the daemon checks interruption text against the live agent tree and writes counts in the reader's number locale. It uses ICU decimal formatting for the same grouping as the desktop and uses the same Unicode mark classes for indexing and highlighting so that marks that spell sounds stay in their words. A streamed reply counts once, at its first readable piece. Both shapes are in the §Plan-001 block above. `transcript.search` sits in the `transcript` namespace with the session's other row reads and is registered in [§Transcript Method-Name Registry](./transcript-payloads.md#transcript-method-name-registry). The renderer walks no rows it does not hold, which is the whole reason the read is daemon-side. The index behind both is the daemon's own full-text index on Tantivy over session titles, message text, tool calls, session group names and tags, fed from the daemon's SQLite database through an outbox ([ADR-041](../../decisions/041-session-search-on-tantivy.md), [Session Search Index Tables §Session Search Index](../schemas/local-sqlite-session-search-tables.md#session-search-index)).

**The inspector follows the session’s tags and addresses.** `SessionRecord.tags` supplies the first list. On open and after tag changes, `session.context.subscribe` sends the complete list as `{tags}`. The list keeps the first spelling of each tag for that session, in case-fold order. An empty list clears the chips. `session.tag.list` suggests tags across all sessions. `SessionRecord.addresses` supplies the first list for `Copy address`. On each open, `session.context.subscribe` sends the current list as `{addresses}`, even if the provider has yet to report context usage. A listener that starts, fails or stops changes that list. An empty list or the end of the stream clears the addresses. The daemon serves the messaging tools to providers as described in [orchestration payloads](./orchestration-payloads.md).

**`Copy link` and `sidekicks open <address>` mint no method.** A session's link is `sidekicks://session/<id>`, one form with one function that composes it and one that parses it in `crates/sidekicks-contracts/js`, and three places share it: the session's `Copy link` copies it as one plain line, main's link handler routes it, and `sidekicks open <address>` on the CLI hands it to the running app through the platform's own registered link type, so it adds no second path into the app and carries nothing the address does not. The link handler is in the main process ([Spec-021 §Main Process Responsibilities](../../specs/021-desktop-app-and-renderer.md#main-process-responsibilities)): it parses the link, drops a malformed one, and hands the renderer only the parsed `SessionId` through `window.subscribeToNavigationRequest`. No daemon wire surface is involved.
