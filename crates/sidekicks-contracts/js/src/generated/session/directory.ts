// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The session directory as a client reads and moves it: the live sessions list, creating, converting and forking a session, moving its working folder and the details of the refusals a lost one raises, and the terminal pane's overview.

import type {
  AgentBindingOverrides,
  AgentDefinitionId,
  AgentId,
  AgentProviderBinding,
  AgentResolvedConfiguration,
} from "../agent/definition.js";
import type { EffortToggleSelection } from "../agent/provider-binding.js";
import type { ChangeRequestIdentity, ReviewContext } from "../git/hosting.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse, SubscriptionId } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { Place } from "../place.js";
import type { ProjectId } from "../project.js";
import type { ProviderOptionSetting } from "../provider/declaration.js";
import type { RuntimeBindingId } from "../provider/driver/runtime-binding.js";
import type { ProviderId } from "../provider/id.js";
import type { GitObjectId } from "../repo/git-reads.js";
import type { ExecutionMode, RepoMountId } from "../repo/mount.js";
import type { WorkflowDefinitionId } from "../workflow/definition/document.js";
import type { WorktreeId } from "../worktree/lifecycle.js";
import type { PermissionLevel, SessionMode } from "./controls/methods.js";
import type { SessionConvertRequest, SessionConvertResponse } from "./convert.js";
import type { SessionGroupId } from "./groups.js";
import type { EventCursor, SessionId } from "./id.js";
import type {
  SessionEventSubscribeRequest,
  SessionShape,
  SessionState,
  SessionStreamFrame,
} from "./methods.js";
import type { ConversationWriter } from "./ownership.js";
import type {
  SessionRestoreFailure,
  SessionRestoreFileOutcome,
  SessionRestorePreviewResponse,
} from "./restore.js";

/**
 * How old a `running` or `waiting` reading may be before a reader stops believing it: three
 * missed renewals, so a daemon that stopped publishing never leaves a row claiming work.
 */
export const SESSION_ACTIVITY_STALE_AFTER_MS = 45000 as const;

/**
 * What a session is doing, as the daemon derives it: exactly one of five, and no client invents a
 * sixth. `waiting` is waiting on the person; `failed` is a session that died, kept apart from one
 * that finished (`done`).
 */
export type SessionActivity = "running" | "waiting" | "done" | "failed" | "idle";
/**
 * A session with damaged history opens read-only through its last readable event, if any.
 */
export type SessionListDamage =
  | {
      state: "damaged";
    }
  | {
      state: "degraded";
      /**
       * The time of the last readable event.
       */
      lastAppliedAt: WireInstant;
    };
/**
 * One row of the sessions list, everything the row draws from one feed so the list opens no
 * stream per session, split on `shape`.
 */
export type SessionListEntry =
  | {
      shape: "project";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The session's disk, used when selecting local commands and helpers.
       */
      place?: Place;
      /**
       * The workflow whose unattended runs this session holds.
       */
      workflowDefinitionId?: WorkflowDefinitionId;
      /**
       * Its name; absent while untitled, when the row shows `firstMessagePreview`.
       */
      name?: string;
      /**
       * The first message's opening; absent before the first message.
       */
      firstMessagePreview?: string;
      /**
       * Its lifecycle state; archived and closed sessions sit in the `Archived` group.
       */
      state: SessionState;
      /**
       * Present while a transfer makes this conversation read-only on this computer.
       */
      frozen?: boolean;
      /**
       * A create that never finished can still be deleted after an archive or close.
       */
      isCreateUnfinished?: true;
      /**
       * Present only while the session needs a history recovery decision.
       */
      historyDamage?: SessionListDamage;
      /**
       * Present while desktop submissions to the same conversation must wait.
       */
      conversation?: ConversationStatus;
      /**
       * The row's state word.
       */
      activity: SessionActivity;
      /**
       * When the daemon last published `activity`.
       */
      activityRenewedAt: WireInstant;
      /**
       * Present exactly while the session is pinned; pinned rows sit in pin order.
       */
      pinnedAt?: WireInstant;
      /**
       * Whether the person muted the session's notifications.
       */
      muted: boolean;
      /**
       * Present while the session trades messages with another.
       */
      exchange?: SessionExchange;
      /**
       * The age the row shows.
       */
      lastActivityAt: WireInstant;
      /**
       * When the session's current work started: present from its move to `running` from
       * `done`, `failed` or `idle` until it next reads one of those, unchanged across a
       * `waiting` reading inside it.
       */
      workStartedAt?: WireInstant;
      /**
       * The project.
       */
      projectId: ProjectId;
      /**
       * The current conversation this project can continue in the host terminal.
       * The daemon checks the same binding and all active work again at launch.
       */
      terminalBindingId?: RuntimeBindingId;
      /**
       * The branch the daemon holds for the session, so the row costs no git read.
       */
      branch?: string;
      /**
       * The folder name for a linked worktree, absent at the project root.
       */
      worktreeName?: string;
      /**
       * The original branch an app-created worktree was cut from.
       */
      worktreeBase?: string;
      /**
       * The group it sits in.
       */
      group?: SessionListGroup;
    }
  | {
      shape: "chat";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The session's disk, used when selecting local commands and helpers.
       */
      place?: Place;
      /**
       * The workflow whose unattended runs this session holds.
       */
      workflowDefinitionId?: WorkflowDefinitionId;
      /**
       * Its name; absent while untitled, when the row shows `firstMessagePreview`.
       */
      name?: string;
      /**
       * The first message's opening; absent before the first message.
       */
      firstMessagePreview?: string;
      /**
       * Its lifecycle state; archived and closed sessions sit in the `Archived` group.
       */
      state: SessionState;
      /**
       * Present while a transfer makes this conversation read-only on this computer.
       */
      frozen?: boolean;
      /**
       * A create that never finished can still be deleted after an archive or close.
       */
      isCreateUnfinished?: true;
      /**
       * Present only while the session needs a history recovery decision.
       */
      historyDamage?: SessionListDamage;
      /**
       * Present while desktop submissions to the same conversation must wait.
       */
      conversation?: ConversationStatus;
      /**
       * The row's state word.
       */
      activity: SessionActivity;
      /**
       * When the daemon last published `activity`.
       */
      activityRenewedAt: WireInstant;
      /**
       * Present exactly while the session is pinned; pinned rows sit in pin order.
       */
      pinnedAt?: WireInstant;
      /**
       * Whether the person muted the session's notifications.
       */
      muted: boolean;
      /**
       * Present while the session trades messages with another.
       */
      exchange?: SessionExchange;
      /**
       * The age the row shows.
       */
      lastActivityAt: WireInstant;
      /**
       * When the session's current work started: present from its move to `running` from
       * `done`, `failed` or `idle` until it next reads one of those, unchanged across a
       * `waiting` reading inside it.
       */
      workStartedAt?: WireInstant;
      /**
       * The files in the chat's folder; absent while the folder is being made.
       */
      documentCount?: number;
    };
/**
 * One change to the list after the acknowledgment, each carrying `chatCount` as it stands after
 * the change.
 */
export type SessionListChange =
  | {
      kind: "page";
      /**
       * The sessions, at least one.
       *
       * @minItems 1
       */
      sessions: [SessionListEntry, ...SessionListEntry[]];
      /**
       * The chats in the live list.
       */
      chatCount: number;
      /**
       * Whether the list is now whole.
       */
      isComplete: boolean;
    }
  | {
      kind: "upsert";
      /**
       * The entry.
       */
      entry: SessionListEntry;
      /**
       * Refresh the public webhook list for this session. No grant or credential is carried.
       */
      webhooksChanged?: true;
      /**
       * The chats in the live list.
       */
      chatCount: number;
    }
  | {
      kind: "remove";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The chats in the live list.
       */
      chatCount: number;
    };
/**
 * Where a new session works, split on `kind`.
 */
export type SessionBinding = SessionChatBinding | SessionProjectBinding;
/**
 * What `session.create` takes: where the session works and who leads it. Only a project session
 * is filed in a group.
 */
export type SessionCreateRequest =
  | {
      /**
       * The draft's session-only effort command, rechecked against the selected account.
       */
      effortToggle?: EffortToggleSelection;
      /**
       * The key that makes a repeated create one session.
       */
      clientIdempotencyKey: string;
      /**
       * The project's mount.
       */
      binding: SessionProjectBinding;
      /**
       * The lead, as the app chose it; a session is born with its lead.
       */
      lead: SessionLead;
      /**
       * Let the provider choose the model on first opening. The lead's model id is a
       * preview and cannot be paired with a selected window. Effort is independent.
       */
      useProviderModel?: true;
      /**
       * The draft's chosen access, or the provider's starting level when absent.
       */
      permissionLevel?: PermissionLevel;
      /**
       * The draft's chosen mode, or the provider's starting mode when absent.
       */
      sessionMode?: SessionMode;
      /**
       * The group of its project to file the session in.
       */
      groupId?: SessionGroupId;
    }
  | {
      /**
       * The draft's session-only effort command, rechecked against the selected account.
       */
      effortToggle?: EffortToggleSelection;
      /**
       * The key that makes a repeated create one session.
       */
      clientIdempotencyKey: string;
      /**
       * The managed workspace.
       */
      binding: SessionChatBinding;
      /**
       * The lead, as the app chose it; a session is born with its lead.
       */
      lead: SessionLead;
      /**
       * Let the provider choose the model on first opening. The lead's model id is a
       * preview and cannot be paired with a selected window. Effort is independent.
       */
      useProviderModel?: true;
      /**
       * The draft's chosen access, or the provider's starting level when absent.
       */
      permissionLevel?: PermissionLevel;
      /**
       * The draft's chosen mode, or the provider's starting mode when absent.
       */
      sessionMode?: SessionMode;
      /**
       * Never present: a chat sits in no group.
       */
      groupId?: never;
    }
  | {
      /**
       * The key that makes a repeated create one session.
       */
      clientIdempotencyKey: string;
      /**
       * Where the session works.
       */
      binding: SessionBinding;
      /**
       * The saved sidekick to run as the lead.
       */
      leadDefinitionId: AgentDefinitionId;
      /**
       * Reuse the sidekick's open scratch chat.
       */
      scratch?: true;
      /**
       * Use these choices in place of the corresponding saved settings.
       */
      lead?: AgentBindingOverrides;
      /**
       * The draft's chosen access.
       */
      permissionLevel?: PermissionLevel;
      /**
       * The draft's chosen mode.
       */
      sessionMode?: SessionMode;
      /**
       * The project group in which to file this session.
       */
      groupId?: SessionGroupId;
    };
/**
 * Why a retained Try it session could not take a fresh definition.
 */
export type ScratchSessionFailure =
  | "chatArchived"
  | "projectAttached"
  | "controlsChanged"
  | "locationChanged"
  | "providerMismatch"
  | "accountMismatch"
  | "scratchChanged"
  | "scratchBusy"
  | "historyDamaged";
/**
 * The fork. A project fork lands on a new worktree cut from the parent's current one; a chat fork
 * gets its own managed workspace and has no worktree.
 */
export type SessionForkResponse =
  | {
      shape: "project";
      /**
       * The fork.
       */
      sessionId: SessionId;
      /**
       * Its worktree.
       */
      worktreeId: WorktreeId;
      /**
       * Changes put back into the new worktree, including each path skipped.
       */
      files?: SessionRestoreFileOutcome;
      /**
       * Any files the fork could not put back.
       */
      failure?: SessionRestoreFailure;
    }
  | {
      shape: "chat";
      /**
       * The fork.
       */
      sessionId: SessionId;
    };
/**
 * When a working-folder move takes effect.
 */
export type SessionWorkingFolderDisposition = "applied" | "pending" | "dropped";
/**
 * Whether Remote Control is on.
 */
export type RemoteControlState = "on" | "off";

/**
 * The line a session's row shows in place of its branch or document count while it trades
 * messages with another session: the other session and how many messages the two have traded
 * since the person last wrote in either.
 */
export interface SessionExchange {
  /**
   * The other session.
   */
  peerSessionId: SessionId;
  /**
   * Its name.
   */
  peerName: string;
  /**
   * The messages traded.
   */
  messageCount: number;
  /**
   * The sender event identifying this exchange at the last counted message.
   */
  latestEventId: string;
}
/**
 * The group of its project a session sits in, named as the list draws it.
 */
export interface SessionListGroup {
  /**
   * The group.
   */
  groupId: SessionGroupId;
  /**
   * Its name.
   */
  name: string;
}
/**
 * Independent ownership, including an idle terminal, leaves desktop activity unchanged.
 */
export interface ConversationStatus {
  /**
   * Whether another writer holds the conversation or ownership is uncertain.
   */
  writer: ConversationWriter;
  /**
   * Present only for work, a wait or idleness reported by the independent client.
   */
  activity?: SessionActivity;
}
/**
 * `session.subscribe`'s acknowledgment: the subscription, the first page of every session as it
 * stands, and `chatCount`, the chats in the live list as the daemon counts them, so no reader
 * counts. While `isComplete` is false the rest of the list follows as `page` changes, before any
 * other change.
 */
export interface SessionSubscribeResponse {
  /**
   * The subscription.
   */
  subscriptionId: SubscriptionId;
  /**
   * The first page of sessions.
   */
  sessions: SessionListEntry[];
  /**
   * The chats in the live list.
   */
  chatCount: number;
  /**
   * Whether the list is whole.
   */
  isComplete: boolean;
}
/**
 * A chat works in a managed workspace the daemon makes for it in the same step.
 */
export interface SessionChatBinding {
  /**
   * `chat`.
   */
  kind: "chat";
}
/**
 * The reviewed revision a draft must open. The host verifies the selection on first send.
 */
export interface SessionRequestHead {
  /**
   * The request in the attached repository.
   */
  request: ChangeRequestIdentity;
  /**
   * The exact commit shown in Review, including a source fork's commit.
   */
  headCommitId: GitObjectId;
  /**
   * The permanent request and account identities from the same reading.
   */
  reviewContext: ReviewContext;
}
/**
 * A project session binds to the project's mount in the same step, working in a worktree of its
 * own (`provisionedWorktree`) or in the project's checkout (`boundRoot`).
 */
export interface SessionProjectBinding {
  /**
   * `project`.
   */
  kind: "project";
  /**
   * The project.
   */
  projectId: ProjectId;
  /**
   * Where in it the session works.
   */
  executionMode: ExecutionMode;
  /**
   * Require this head in the existing checkout or start the new worktree from it.
   */
  requestHead?: SessionRequestHead;
}
/**
 * The lead as the app chose it: its provider, model and effort, and its output speed where one
 * was picked. It names no account: the daemon resolves that.
 */
export interface SessionLead {
  /**
   * The provider.
   */
  providerName: ProviderId;
  /**
   * The model.
   */
  modelId: string;
  /**
   * The requested effort, or `null` to leave the choice to the provider.
   */
  effort: string | null;
  /**
   * The output speed, where one was picked; a saved definition leaves it absent.
   */
  outputSpeed?: string;
  /**
   * The values of the session options the driver declares, where any was set; an option
   * left out keeps the provider's own value, and a saved definition leaves it absent.
   *
   * @minItems 1
   */
  options?: [ProviderOptionSetting, ...ProviderOptionSetting[]];
  /**
   * The larger window chosen, in tokens, recorded when picked and sent on every resume
   * and turn; absent is the model's default window.
   */
  largerWindow?: number;
}
/**
 * The session, its current lead binding and the controls in effect at the time of the reply.
 */
export interface SessionCreateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Its shape.
   */
  shape: SessionShape;
  /**
   * Its state.
   */
  state: SessionState;
  /**
   * Where it runs, written at its creation and never changed; absent on macOS and Linux.
   */
  place?: Place;
  /**
   * Whether this answers a key whose session already existed.
   */
  isReplay: boolean;
  /**
   * Where the session works in its mount.
   */
  executionMode: ExecutionMode;
  /**
   * The session's lead agent.
   */
  agentId: AgentId;
  /**
   * The lead's resolved binding.
   */
  lead: AgentProviderBinding;
  /**
   * The event that supplied the lead binding, for a first send still copying files.
   */
  leadSequence: number;
  /**
   * A move already waiting to replace this binding on the next opening.
   */
  pendingSwitchId?: string;
  /**
   * The current model is a preview or a provider selection, with no manual replacement.
   */
  useProviderModel?: true;
  /**
   * The applied definition snapshot. Scratch replies include the current lead selection.
   */
  resolvedConfiguration?: AgentResolvedConfiguration;
  /**
   * The session's access at this read. A provisioning session cannot run yet.
   */
  permissionLevel: PermissionLevel;
  /**
   * The session's current Build or Plan mode.
   */
  sessionMode: SessionMode;
}
/**
 * Looks up a draft's unanswered create without starting a session.
 */
export interface SessionCreateReadRequest {
  /**
   * The original create key.
   */
  clientIdempotencyKey: string;
}
/**
 * The session already made for a draft, if its first write landed.
 */
export interface SessionCreateReadResponse {
  /**
   * The session as it reads now, or null if the key made no session.
   */
  session: SessionCreateResponse | null;
}
/**
 * The message through which a proposed fork copies the conversation.
 */
export interface SessionForkPreviewRequest {
  /**
   * The source session.
   */
  sessionId: SessionId;
  /**
   * The last message to include.
   */
  anchorCursor: EventCursor;
}
/**
 * The history and files a fork takes with it.
 */
export interface SessionForkPreviewResponse {
  /**
   * Lead turns through the selected message.
   */
  turnCount: number;
  /**
   * The checkout the fork takes its base from, absent for a chat.
   */
  workingFolder?: string;
  /**
   * The first available branch name for the new checkout.
   */
  worktreeName?: string;
  /**
   * The current commit of that checkout.
   */
  baseCommit?: GitObjectId;
  /**
   * The files the new worktree puts back where the session continued after this message.
   */
  files?: SessionRestorePreviewResponse;
}
/**
 * Forks a session from a message: a new session of the same shape carrying every row up to and
 * including `anchorCursor`. Absent `name` leaves the fork untitled.
 */
export interface SessionForkRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The last message the fork carries.
   */
  anchorCursor: EventCursor;
  /**
   * The fork's name.
   */
  name?: string;
  /**
   * The key that makes a repeated fork one fork.
   */
  clientIdempotencyKey: string;
}
/**
 * Moves a project session's working folder to `path`: the folder of any worktree git lists for the
 * project's repository, or the repository's own checkout. Asking for the folder the session is
 * already in cancels a pending move, and a later request replaces a pending one.
 */
export interface SessionWorkingFolderUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The folder.
   */
  path: string;
}
/**
 * The `session.workingFolder.update` result.
 */
export interface SessionWorkingFolderUpdateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * When the move takes effect.
   */
  disposition: SessionWorkingFolderDisposition;
  /**
   * The folder.
   */
  path: string;
}
/**
 * The details of a `session.workingFolder.missing` refusal: the session, and on a send's refusal
 * either the mount whose own folder cannot be reached, which `repoMount.move` takes, or, while
 * that folder reads healthy, the folder itself as `session.workingFolder.update` takes it. A
 * chat's own folder is named by neither, since both refuse it.
 */
export interface SessionWorkingFolderMissingDetails {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The project's mount, present only on a send's refusal whose mount reads `unreachable`, and
   * absent for a chat's own mount, which `repoMount.move` refuses.
   */
  repoMountId?: RepoMountId;
  /**
   * The project's own folder, present only on a send's refusal whose mount reads healthy;
   * absent for a mount no longer stored.
   */
  path?: string;
}
/**
 * The details of a `session.workingFolder.identityMismatch` refusal: the session, the mount that
 * `repoMount.reattach` and `repoMount.move` take, and whether its folder is still a repository.
 */
export interface SessionWorkingFolderIdentityMismatchDetails {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The project's mount, absent for a chat's own mount, which `repoMount.reattach` and
   * `repoMount.move` refuse.
   */
  repoMountId?: RepoMountId;
  /**
   * Whether git still answers for the folder; a re-attach needs a repository there.
   */
  isRepository: boolean;
}
/**
 * The details of a `session.worktree.branchGone` refusal: the session, its branch, and the
 * project's own folder as `session.workingFolder.update` takes it.
 */
export interface SessionWorktreeBranchGoneDetails {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The branch the tree was on.
   */
  branch: string;
  /**
   * The project's own folder.
   */
  path: string;
}
/**
 * The `session.pendingWorkingFolder.changed` payload: the move that waits for the session's run
 * to end, as `session.read`'s `pendingWorkingFolder` reads it after the change, so every window
 * of the session follows one value, and the move the run boundary dropped for a tree removed or
 * deleted outside the app.
 */
export interface SessionPendingWorkingFolderChangedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The move that waits now, or `null` when none does.
   */
  pendingWorkingFolder: {
    /**
     * The folder it moves to.
     */
    path: string;
  } | null;
  /**
   * The move the run boundary dropped because the tree it went to was removed or deleted
   * outside the app, present only on such a drop, whose `pendingWorkingFolder` is `null`.
   * An in-app removal also reports the clear in `session.sweptToCheckout` when it moves
   * this session back to the repository root.
   */
  removedTreeMove?: {
    /**
     * The folder the dropped move went to, the removed tree's.
     */
    path: string;
  };
}
/**
 * The terminal pane's held read. The daemon answers once its sessions list or any session's agent
 * list moves past `afterRevision`, or after 10 s with nothing changed.
 */
export interface SessionOverviewReadRequest {
  /**
   * The revision the pane last drew.
   */
  afterRevision: number;
}
/**
 * One agent under a session in the terminal pane.
 */
export interface SessionOverviewAgent {
  /**
   * The agent's name.
   */
  name: string;
  /**
   * Its provider.
   */
  provider: ProviderId;
  /**
   * What it is doing.
   */
  state: SessionActivity;
}
/**
 * One session in the terminal pane; `title` is absent while the session is untitled.
 */
export interface SessionOverviewSession {
  /**
   * The session.
   */
  id: SessionId;
  /**
   * Its title.
   */
  title?: string;
  /**
   * Its lead's provider.
   */
  provider: ProviderId;
  /**
   * What it is doing.
   */
  state: SessionActivity;
  /**
   * Its agents.
   */
  agents: SessionOverviewAgent[];
}
/**
 * What the terminal pane draws: every session with its agents and Remote Control's state, read
 * from the projections behind `session.subscribe` and `agent.subscribe`. The next read sends
 * `revision` back as `afterRevision`.
 */
export interface SessionOverviewReadResponse {
  /**
   * The revision drawn.
   */
  revision: number;
  /**
   * The sessions.
   */
  sessions: SessionOverviewSession[];
  /**
   * Remote Control.
   */
  remoteControl: {
    /**
     * Its state.
     */
    state: RemoteControlState;
  };
}

export { validateSessionPendingWorkingFolderChangedPayload } from "../checks/session/directory.js";

/** The methods of {@link SESSION_DIRECTORY_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionDirectoryMethodDescriptors {
  readonly "session.create": {
    readonly method: "session.create";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "session.create.read": {
    readonly method: "session.create.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.subscribe": {
    readonly method: "session.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.event.subscribe": {
    readonly method: "session.event.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.convert": {
    readonly method: "session.convert";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "session.fork.preview": {
    readonly method: "session.fork.preview";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.fork": {
    readonly method: "session.fork";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "session.workingFolder.update": {
    readonly method: "session.workingFolder.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.overview.read": {
    readonly method: "session.overview.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_DIRECTORY_METHOD_DESCRIPTORS}. */
export interface SessionDirectoryMethodTypes {
  readonly "session.create": {
    readonly params: SessionCreateRequest;
    readonly result: SessionCreateResponse;
  };
  readonly "session.create.read": {
    readonly params: SessionCreateReadRequest;
    readonly result: SessionCreateReadResponse;
  };
  readonly "session.subscribe": {
    readonly params: EmptyPayload;
    readonly result: SessionSubscribeResponse;
    readonly emission: SessionListChange;
  };
  readonly "session.event.subscribe": {
    readonly params: SessionEventSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: SessionStreamFrame;
  };
  readonly "session.convert": {
    readonly params: SessionConvertRequest;
    readonly result: SessionConvertResponse;
  };
  readonly "session.fork.preview": {
    readonly params: SessionForkPreviewRequest;
    readonly result: SessionForkPreviewResponse;
  };
  readonly "session.fork": {
    readonly params: SessionForkRequest;
    readonly result: SessionForkResponse;
  };
  readonly "session.workingFolder.update": {
    readonly params: SessionWorkingFolderUpdateRequest;
    readonly result: SessionWorkingFolderUpdateResponse;
  };
  readonly "session.overview.read": {
    readonly params: SessionOverviewReadRequest;
    readonly result: SessionOverviewReadResponse;
  };
}
/** The session directory methods' wire contract: name, procedure type and types. */
export const SESSION_DIRECTORY_METHOD_DESCRIPTORS: SessionDirectoryMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.create": /* @__PURE__ */ Object.freeze({
      method: "session.create",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "session.create.read": /* @__PURE__ */ Object.freeze({
      method: "session.create.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.subscribe": /* @__PURE__ */ Object.freeze({
      method: "session.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.event.subscribe": /* @__PURE__ */ Object.freeze({
      method: "session.event.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.convert": /* @__PURE__ */ Object.freeze({
      method: "session.convert",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "session.fork.preview": /* @__PURE__ */ Object.freeze({
      method: "session.fork.preview",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.fork": /* @__PURE__ */ Object.freeze({
      method: "session.fork",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "session.workingFolder.update": /* @__PURE__ */ Object.freeze({
      method: "session.workingFolder.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.overview.read": /* @__PURE__ */ Object.freeze({
      method: "session.overview.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
