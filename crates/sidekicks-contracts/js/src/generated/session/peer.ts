// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Machine-to-machine session tool requests and results.

import type {
  ArtifactIngestWriteRequest,
  ArtifactIngestWriteResponse,
} from "../artifacts/ingest.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { ProviderId } from "../provider/id.js";
import type { RunId } from "../run/id.js";
import type { QueueItemId } from "../run/queue.js";
import type { Tag, TagList } from "../tag.js";
import type { WorktreeId } from "../worktree/lifecycle.js";
import type { PermissionLevel } from "./controls/methods.js";
import type { SessionLead } from "./directory.js";
import type { EventCursor, SessionId } from "./id.js";
import type { SessionMessageState, SessionWaitEnd } from "./messaging.js";
import type { SessionSearchCursor } from "./methods.js";

/**
 * What a listed session is doing.
 */
export type SessionListState =
  | {
      kind: "working";
      /**
       * What the turn is doing, in a few words.
       */
      doing: string;
    }
  | {
      kind: "idle";
    }
  | {
      kind: "waitingOnPerson";
      /**
       * What it is asking.
       */
      what: string;
    }
  | {
      kind: "notReachable";
    }
  | {
      kind: "reported";
      /**
       * The provider's word; `None` where it gave none.
       */
      status?: string;
    };
/**
 * What a read takes beside the messages.
 */
export type Include = "tools" | "outputs" | "changes";
/**
 * How closely a related session must be related to be returned.
 */
export type Relevance = "high" | "medium" | "any";
/**
 * One bounded page or the same refusal a local search returns.
 */
export type SessionPeerSearchResponse =
  | {
      kind: "page";
      /**
       * The matches on this computer only.
       *
       * @maxItems 256
       */
      hits: PeerHit[];
      /**
       * Position within this computer's result, absent at its end.
       */
      nextCursor?: SessionSearchCursor;
    }
  | {
      kind: "refused";
      /**
       * Words for the calling model.
       */
      words: string;
    };
/**
 * A confirmed recipient or a refusal. Neither result claims a message was delivered.
 */
export type SessionPeerStartResponse =
  | {
      kind: "created";
      /**
       * Immutable recipient for first delivery.
       */
      target: PeerTarget;
      /**
       * Session display name.
       */
      name: string;
      /**
       * Title qualified for any duplicate on the owner using the caller's scoped id.
       */
      label: string;
      /**
       * Chosen provider name.
       */
      provider: string;
      /**
       * Selected model or a labelled preview.
       */
      model: string;
      /**
       * Project display name or Chat.
       */
      project: string;
      /**
       * The source name when the copy took its stricter level.
       */
      copiedFrom?: string;
      /**
       * The checkout to verify again on delivery.
       */
      opening: PeerOpening;
    }
  | {
      kind: "refused";
      /**
       * Session already created when its checkout or another preparation failed.
       */
      created?: SessionId;
      /**
       * The committed title, when the owner could still read the creation.
       */
      name?: string;
      /**
       * The owner's explanation.
       */
      words: string;
    };
/**
 * Private to the two computers. Both kinds are scoped to the selected conversation.
 */
export type PeerWaitTurn =
  | {
      kind: "hosted";
      /**
       * Checked against the selected session before reading its outcome.
       */
      runId: RunId;
    }
  | {
      kind: "terminal";
      /**
       * The same opaque reference the provider uses to resume a page.
       */
      turn: string;
    };
/**
 * A durable position or the result to give the original waiting session.
 */
export type PeerWaitResponse =
  | {
      kind: "watch";
      /**
       * The selected turn.
       */
      continuation: PeerWaitTurn;
    }
  | {
      kind: "ended";
      /**
       * Use the same outcome and wording as for a local wait.
       */
      end: SessionWaitEnd;
    };
/**
 * A tool whose transcript differs from the answer to the calling model.
 */
export type SessionPeerReply =
  | {
      kind: "answer";
      /**
       * The full model reply, including its continuation.
       */
      words: string;
      /**
       * The visible lines for the transcript and copy.
       */
      display: string;
    }
  | {
      kind: "positionRefused";
      /**
       * The original refusal from the owner.
       */
      words: string;
    }
  | {
      kind: "refused";
      /**
       * The explanation for the caller.
       */
      words: string;
    };
/**
 * Words for the calling model. Internal faults do not cross this boundary.
 */
export type SessionPeerAnswer =
  | {
      kind: "answer";
      /**
       * The result to display.
       */
      words: string;
    }
  | {
      kind: "refused";
      /**
       * The explanation for the caller.
       */
      words: string;
    };
/**
 * Receipt from the owner, never a new delivery request.
 */
export type PeerReceipt =
  | {
      kind: "missing";
    }
  | {
      kind: "recorded";
      /**
       * Last committed progress.
       */
      state: SessionMessageState;
      /**
       * No later receipt can advance this delivery.
       */
      finished: boolean;
      /**
       * Only the receipt of a message that opened a current lead turn has this.
       */
      turn?: PeerTurn;
      /**
       * A refusal, failure or uncertain delivery.
       */
      reason?: string;
      /**
       * How the receiving turn ended.
       */
      end?: SessionWaitEnd;
    };

/**
 * One session as `session_list` prints it; `session_search` prints its hits the same way.
 */
export interface SessionListLine {
  /**
   * The session's name.
   */
  name: string;
  /**
   * The session's id.
   */
  id: string;
  /**
   * The provider's name as the person reads it.
   */
  provider: string;
  /**
   * The model's name as the person reads it; `None` where the provider does not say.
   */
  model?: string;
  /**
   * The session's project; `None` for a chat and for a session typed in a terminal whose
   * provider names no folder.
   */
  project?: string;
  /**
   * The computer the session runs on.
   */
  computer: string;
  /**
   * What the session is doing.
   */
  state: SessionListState;
  /**
   * The session's last message, where it has one.
   */
  lastMessage?: string;
  /**
   * Whether this is the calling session, whose line drops its state and last message.
   */
  isCallingSession: boolean;
}
/**
 * `session_read`'s arguments. `lines` and `search` read one output, so they come only with
 * `output`; `turns` and `around` each pick the turns, so they never come together.
 */
export interface SessionReadArguments {
  /**
   * A session name or id. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  session: string;
  /**
   * How many of the latest turns. Omit for the last answer only. Not with around. A whole number of at least 1.
   */
  turns?: number;
  /**
   * A hit id from session_search; returns the turns around it. Not with turns. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  around?: string;
  /**
   * Any of "tools", "outputs", "changes". Omit for messages only.
   */
  include?: Include[];
  /**
   * One tool output's or message's id, from an earlier read or a cut row's last line, to read it alone by its lines. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  output?: string;
  /**
   * With output: a range such as "1-200" or "-50" (the last 50). Lines count from 1, and a range's first line is at most its last.
   */
  lines?: string;
  /**
   * With output: return only the lines that match this text, with their line numbers. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  search?: string;
  /**
   * The next_cursor from the previous page. 1 to 512 characters, not only whitespace, with no NUL character.
   */
  cursor?: string;
}
/**
 * The record and the provider conversation it represented at selection.
 */
export interface PeerTarget {
  /**
   * The owner's directory id, never a provider's native text.
   */
  sessionId: SessionId;
  /**
   * Present when the owner could verify the exact conversation.
   */
  conversation?: SessionId;
}
/**
 * A question for a hidden, read-only copy on the receiving computer.
 */
export interface SessionPeerAskRequest {
  /**
   * The conversation reported before the calling session chose it.
   */
  target: PeerTarget;
  /**
   * The same self-contained question accepted by the provider-facing tool.
   */
  question: string;
}
/**
 * `session_search`'s arguments. A search names words, a related session, a group or a tag.
 */
export interface SessionSearchArguments {
  /**
   * Words to find. Omit to search by related_to, group or tag alone. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  query?: string;
  /**
   * A session name or id. Returns sessions related to it (started by it, copied from it, messaged, asked, mentioned, or linked on purpose), each with its reason. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  related_to?: string;
  /**
   * With related_to: "high", "medium" or "any". Default "medium".
   */
  relevance?: Relevance;
  /**
   * Narrow to this group, tag or project. The group's name: 1 to 256 characters, not only whitespace, with no NUL character.
   */
  group?: string;
  /**
   * Narrow to this group, tag or project. The tag: lowercase, no spaces, "/" nests it ("billing/stripe"), at most 256 characters.
   */
  tag?: Tag;
  /**
   * Narrow to this group, tag or project. The project's name: 1 to 256 characters, not only whitespace, with no NUL character.
   */
  project?: string;
  /**
   * The next_cursor from the previous page of the same search. Keep the other fields unchanged. 1 to 512 characters, not only whitespace, with no NUL character.
   */
  cursor?: string;
}
/**
 * One match in a session's text.
 */
export interface HitPreview {
  /**
   * The hit's id, which `session_read`'s `around` takes.
   */
  id: EventCursor;
  /**
   * The text around the match.
   */
  preview: string;
}
/**
 * One ranked result. The directory owns the display name and the scoped id.
 */
export interface PeerHit {
  /**
   * Identity at the time the search was served.
   */
  target: PeerTarget;
  /**
   * Best match when searching text.
   */
  hit?: HitPreview;
  /**
   * The strongest link to the selected conversation.
   */
  reason?: string;
}
/**
 * The remaining space in the calling tool's page and the filters to apply here.
 */
export interface SessionPeerSearchRequest {
  /**
   * A related session must be present here, under its exact local id.
   */
  arguments: SessionSearchArguments;
  /**
   * The identity corresponding to `related_to`, checked on the receiving computer.
   */
  related?: PeerTarget;
  /**
   * Maximum matches the source can still accept.
   */
  limit: number;
}
/**
 * The options one computer offers, with no other machines' settings.
 */
export interface SessionPeerOptionsResponse {
  /**
   * Projects and providers with an available catalog.
   */
  count: number;
  /**
   * The tool's rendered choices and any provider-specific errors.
   */
  words: string;
}
/**
 * `session_update`'s arguments: the session and at least one change to it.
 */
export interface SessionPeerUpdateRequest {
  /**
   * A session name or id, or "this". 1 to 256 characters, not only whitespace, with no NUL character.
   */
  session: PeerTarget;
  /**
   * The new name. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  name?: string;
  /**
   * true or false.
   */
  archived?: boolean;
  /**
   * true or false.
   */
  pinned?: boolean;
  /**
   * Tags, lowercase, no spaces; "/" nests them ("billing/stripe"). Each at most 256 characters.
   */
  add_tags?: TagList;
  /**
   * Tags, lowercase, no spaces; "/" nests them ("billing/stripe"). Each at most 256 characters.
   */
  remove_tags?: TagList;
  /**
   * A session name or id to mark as related, or to unmark. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  link?: PeerTarget;
  /**
   * A session name or id to mark as related, or to unmark. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  unlink?: PeerTarget;
}
/**
 * `session_group`'s arguments: a group and one thing to do to it. `delete: true` ungroups the
 * group and cannot be combined with another action.
 */
export interface SessionPeerGroupRequest {
  /**
   * The group's name in the project. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  group: string;
  /**
   * A session name or id to select its project without moving it, or "this". 1 to 256 characters, not only whitespace, with no NUL character.
   */
  project_session?: PeerTarget;
  /**
   * Session names or ids; "this" means the session you are in. Each 1 to 256 characters, not only whitespace, with no NUL character.
   */
  add?: PeerTarget[];
  /**
   * Session names or ids; "this" means the session you are in. Each 1 to 256 characters, not only whitespace, with no NUL character.
   */
  remove?: PeerTarget[];
  /**
   * The new name. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  rename_to?: string;
  /**
   * true ungroups all its sessions. Use alone or with project_session.
   */
  delete?: boolean;
}
/**
 * Proof of the selected checkout, without sending a local path.
 */
export interface PeerOpening {
  /**
   * The stored level at creation, including any stricter level of a copied session.
   */
  level: PermissionLevel;
  /**
   * Digest of the owner's working folder selection. Absent outside Git.
   */
  checkout?: string;
  /**
   * A selected branch. A detached checkout has no branch.
   */
  branch?: string;
  /**
   * The fresh tree if a native fork selected one.
   */
  forkTree?: WorktreeId;
}
/**
 * The owner's normal creation inputs. No prompt, file paths or onward destination.
 */
export interface StartSettings {
  /**
   * The provider to inherit on a new thread.
   */
  callerProvider: ProviderId;
  /**
   * A selected model and its options. A pending provider choice is never inherited.
   */
  inherited?: SessionLead;
  /**
   * Explicit session name.
   */
  name?: string;
  /**
   * The receiving computer resolves this name against its own active projects.
   */
  project?: string;
  /**
   * A branch name or the request to make a new one.
   */
  branch?: string;
  /**
   * Short branch suggestion, derived on the caller without forwarding the prompt.
   */
  branchSeed?: string;
  /**
   * An explicit checkout name within the receiving project.
   */
  worktree?: string;
  /**
   * A group in that same project.
   */
  group?: string;
  /**
   * An explicit provider id or display name.
   */
  provider?: string;
  /**
   * Explicit model override.
   */
  model?: string;
  /**
   * Explicit effort override.
   */
  effort?: string;
}
/**
 * A single approved start, scoped to the authenticated calling computer.
 */
export interface SessionPeerStartRequest {
  /**
   * The session that approved the tool.
   */
  source: SessionId;
  /**
   * The original provider operation, also used for its first message.
   */
  messageId: QueueItemId;
  /**
   * A fork can only tighten this level.
   */
  level: PermissionLevel;
  /**
   * A conversation resolved on this computer. A native copy stays on its owner.
   */
  from?: PeerTarget;
  /**
   * Names and defaults, checked by the destination's normal creation service.
   */
  settings: StartSettings;
}
/**
 * A message that opened a specific turn in a hosted run.
 */
export interface PeerTurn {
  /**
   * The opening message's receipt.
   */
  messageId: QueueItemId;
  /**
   * The owner's run.
   */
  runId: RunId;
  /**
   * The exact turn in that run.
   */
  turnNumber: number;
}
/**
 * Without an opening the owner can explain the current state but cannot stop it.
 */
export interface SessionPeerStopRequest {
  /**
   * The session on the authenticated sending computer.
   */
  source: SessionId;
  /**
   * The selected conversation.
   */
  target: PeerTarget;
  /**
   * Captured before the caller looked up the session.
   */
  turn?: PeerTurn;
}
/**
 * Select a turn once, or wait for the selected turn on this connection.
 */
export interface PeerWaitRequest {
  /**
   * The owner's directory identity.
   */
  target: PeerTarget;
  /**
   * Omitted only when selecting the current turn.
   */
  continuation?: PeerWaitTurn;
}
/**
 * The same immutable file description belongs to the upload and the final message.
 */
export interface PeerFile {
  /**
   * Unique even for two files with identical names or content.
   */
  key: string;
  /**
   * Normalized last component only.
   */
  fileName: string;
  /**
   * Bytes staged when the sender accepted the message.
   */
  size: number;
  /**
   * The artifact pipeline's SHA-256 over those bytes.
   */
  contentHash: string;
}
/**
 * Omit the part to open or resume this exact file. The receiver supplies the stream
 * id and saved byte count. Each subsequent part uses that id and the artifact chunk bound.
 */
export interface PeerFileWrite {
  /**
   * Bound by the owner to the authenticated sending computer and its key.
   */
  route: PeerRoute;
  /**
   * Unchanged across reconnects.
   */
  file: PeerFile;
  /**
   * Bytes for this position in the selected upload.
   */
  part?: ArtifactIngestWriteRequest;
}
/**
 * Local facts for a line, with no home, credentials or transport address.
 */
export interface ReportedSession {
  /**
   * Identity to recheck at use.
   */
  target: PeerTarget;
  /**
   * Only an actual name can address this session. A terminal alias may
   * differ from the owning app's displayed title.
   */
  routeName?: string;
  /**
   * Whether to show the line in the archive.
   */
  archived: boolean;
  /**
   * The owner's group for this session.
   */
  group?: string;
  /**
   * The same status and preview as on the owner.
   */
  line: SessionListLine;
}
/**
 * The next page from this computer only.
 */
export interface SessionPeerListRequest {
  /**
   * Last owner id read, exclusive.
   */
  after?: SessionId;
}
/**
 * Directory lines by owner id. A partial list must not look exhaustive.
 */
export interface SessionPeerListResponse {
  /**
   * Session lines that fit one reply.
   */
  sessions: ReportedSession[];
  /**
   * Continue after the last id.
   */
  more: boolean;
  /**
   * A provider lookup failed on this computer.
   */
  incomplete: boolean;
}
/**
 * Read one selected conversation through the same bounded tool reader.
 */
export interface SessionPeerReadRequest {
  /**
   * The conversation seen on this computer.
   */
  target: PeerTarget;
  /**
   * The checked page request. Its session must be the selected owner's id.
   */
  arguments: SessionReadArguments;
}
/**
 * The channel, not this value, authenticates the source computer.
 */
export interface PeerRoute {
  /**
   * Stable throughout an accepted delivery, even on a new connection.
   */
  messageId: QueueItemId;
  /**
   * The session calling the tool on the sending computer.
   */
  source: SessionId;
  /**
   * The selected owner record and provider conversation.
   */
  target: PeerTarget;
}
/**
 * An approved peer message. Never an input from the person.
 */
export interface PeerMessage {
  /**
   * The immutable address.
   */
  route: PeerRoute;
  /**
   * Session label for presentation only.
   */
  name: string;
  /**
   * Provider-reported mode for presentation. It grants no local authority.
   */
  mode: PermissionLevel;
  /**
   * Previous provider message ids, never shell or provider history.
   */
  hopChain: string[];
  /**
   * Ordered uploaded files. Paths are resolved only on the receiving computer.
   */
  files: PeerFile[];
  /**
   * Only the first prompt carries the owner's creation-time checkout.
   */
  opening?: PeerOpening;
  /**
   * The original message.
   */
  body: string;
}
/**
 * An absent state asks for the latest receipt immediately.
 */
export interface PeerReceiptRequest {
  /**
   * The original submission's route.
   */
  route: PeerRoute;
  /**
   * Stay on this connection until the recorded state advances.
   */
  after?: SessionMessageState;
}

/** The methods of {@link SESSION_PEER_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionPeerMethodDescriptors {
  readonly "session.peer.list": {
    readonly method: "session.peer.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.read": {
    readonly method: "session.peer.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.ask": {
    readonly method: "session.peer.ask";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.search": {
    readonly method: "session.peer.search";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.options": {
    readonly method: "session.peer.options";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.update": {
    readonly method: "session.peer.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.group": {
    readonly method: "session.peer.group";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.start": {
    readonly method: "session.peer.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.stop": {
    readonly method: "session.peer.stop";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.wait": {
    readonly method: "session.peer.wait";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.file.write": {
    readonly method: "session.peer.file.write";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.send": {
    readonly method: "session.peer.send";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.peer.receipt": {
    readonly method: "session.peer.receipt";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_PEER_METHOD_DESCRIPTORS}. */
export interface SessionPeerMethodTypes {
  readonly "session.peer.list": {
    readonly params: SessionPeerListRequest;
    readonly result: SessionPeerListResponse;
  };
  readonly "session.peer.read": {
    readonly params: SessionPeerReadRequest;
    readonly result: SessionPeerReply;
  };
  readonly "session.peer.ask": {
    readonly params: SessionPeerAskRequest;
    readonly result: SessionPeerAnswer;
  };
  readonly "session.peer.search": {
    readonly params: SessionPeerSearchRequest;
    readonly result: SessionPeerSearchResponse;
  };
  readonly "session.peer.options": {
    readonly params: EmptyPayload;
    readonly result: SessionPeerOptionsResponse;
  };
  readonly "session.peer.update": {
    readonly params: SessionPeerUpdateRequest;
    readonly result: SessionPeerAnswer;
  };
  readonly "session.peer.group": {
    readonly params: SessionPeerGroupRequest;
    readonly result: SessionPeerAnswer;
  };
  readonly "session.peer.start": {
    readonly params: SessionPeerStartRequest;
    readonly result: SessionPeerStartResponse;
  };
  readonly "session.peer.stop": {
    readonly params: SessionPeerStopRequest;
    readonly result: SessionPeerReply;
  };
  readonly "session.peer.wait": {
    readonly params: PeerWaitRequest;
    readonly result: PeerWaitResponse;
  };
  readonly "session.peer.file.write": {
    readonly params: PeerFileWrite;
    readonly result: ArtifactIngestWriteResponse;
  };
  readonly "session.peer.send": { readonly params: PeerMessage; readonly result: PeerReceipt };
  readonly "session.peer.receipt": {
    readonly params: PeerReceiptRequest;
    readonly result: PeerReceipt;
  };
}
/** Authenticated daemon tools. Excluded from routed client calls. */
export const SESSION_PEER_METHOD_DESCRIPTORS: SessionPeerMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.peer.list": /* @__PURE__ */ Object.freeze({
      method: "session.peer.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.read": /* @__PURE__ */ Object.freeze({
      method: "session.peer.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.ask": /* @__PURE__ */ Object.freeze({
      method: "session.peer.ask",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.search": /* @__PURE__ */ Object.freeze({
      method: "session.peer.search",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.options": /* @__PURE__ */ Object.freeze({
      method: "session.peer.options",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.update": /* @__PURE__ */ Object.freeze({
      method: "session.peer.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.group": /* @__PURE__ */ Object.freeze({
      method: "session.peer.group",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.start": /* @__PURE__ */ Object.freeze({
      method: "session.peer.start",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.stop": /* @__PURE__ */ Object.freeze({
      method: "session.peer.stop",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.wait": /* @__PURE__ */ Object.freeze({
      method: "session.peer.wait",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.file.write": /* @__PURE__ */ Object.freeze({
      method: "session.peer.file.write",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.send": /* @__PURE__ */ Object.freeze({
      method: "session.peer.send",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.peer.receipt": /* @__PURE__ */ Object.freeze({
      method: "session.peer.receipt",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
