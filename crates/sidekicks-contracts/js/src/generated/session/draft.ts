// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The composer's daemon-held store for one session: the unsent draft with what rides with its words, the staged files, covering part of a staged picture, and the refusals staging can answer with.

import type { ChildHandle } from "../agent/tree.js";
import type {
  AttachmentReferenceList,
  MessageAttachmentSummary,
} from "../artifacts/attachment-reference.js";
import type { ArtifactId } from "../artifacts/id.js";
import type { ArtifactPictureSize } from "../artifacts/operations.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { McpConnectionOrigin } from "../provider/driver/commands.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { WorkspaceId } from "../repo/mount.js";
import type {
  QueueItemId,
  QueuedAgentPick,
  QueuedSkillPick,
  SessionMention,
} from "../run/queue.js";
import type { SessionId } from "./id.js";

/** A draft save carrying a revision that is no longer the draft's current one. */
export const SESSION_DRAFT_REVISION_STALE_CODE = "session.draft.revisionStale" as const;

/** The code for a file the session cannot stage. */
export const SESSION_ATTACHMENT_REFUSED_CODE = "session.attachment.refused" as const;

/**
 * One thing to stage: a local file, an uploaded file or a resource a tool server
 * publishes. A path reaches the daemon only from the main process or the command line; a
 * resource's address names it on its server and is never read as a path.
 */
export type SessionAttachmentItem =
  | {
      kind: "upload";
      /**
       * The key used to start the stream on this session.
       */
      clientStagingId: string;
      /**
       * The authenticated device's uncommitted stream.
       */
      ingestId: string;
      /**
       * The original name for per-item refusals, including an interrupted transfer.
       */
      fileName: string;
    }
  | {
      kind: "file";
      /**
       * The client's id for this one item, so a retried stage never stages it twice.
       */
      clientStagingId: string;
      /**
       * The file's path.
       */
      path: string;
      /**
       * Display name for a paste or a covered copy held under a private temporary name.
       */
      fileName?: string;
      /**
       * Never present on a file.
       */
      origin?: never;
    }
  | {
      kind: "mcpResource";
      /**
       * The client's id for this one item, so a retried stage never stages it twice.
       */
      clientStagingId: string;
      /**
       * The session's name for the server.
       */
      serverName: string;
      /**
       * The resource's own address on the server.
       */
      uri: string;
      /**
       * The listed connection and registration. Absent when the provider reads the URI itself.
       */
      origin?: McpConnectionOrigin;
      /**
       * Retry only this previously refused content, under a new staging id.
       */
      part?: SessionResourcePart;
    };
/**
 * Why the session would not stage a file, by a rule of its own.
 */
export type SessionAttachmentLimitReason = "folder" | "providerTakesNoAttachments" | "cardWaiting";
/**
 * Why one item was not staged: a message's file count with its limit, another session rule, the
 * provider's refusal with its words, a failed copy with the daemon's cause, a disk too full with
 * the room it has, or the ingest being busy.
 */
export type SessionAttachmentRefusalCause =
  | {
      /**
       * Always `session.attachment.refused`.
       */
      code: "session.attachment.refused";
      /**
       * Always `countLimit`.
       */
      reason: "countLimit";
      /**
       * How many files a message takes.
       */
      limit: number;
    }
  | {
      /**
       * Always `session.attachment.refused`.
       */
      code: "session.attachment.refused";
      /**
       * The rule.
       */
      reason: SessionAttachmentLimitReason;
    }
  | {
      /**
       * Always `session.attachment.refused`.
       */
      code: "session.attachment.refused";
      /**
       * Always `providerRefused`.
       */
      reason: "providerRefused";
      /**
       * The provider's own words, shown as given.
       */
      providerMessage: string;
    }
  | {
      /**
       * Always `session.attachment.refused`.
       */
      code: "session.attachment.refused";
      /**
       * Always `copyFailed`.
       */
      reason: "copyFailed";
      /**
       * The daemon's own cause, the text after `·` on the refusal line.
       */
      detail: string;
    }
  | {
      /**
       * Always `artifact.tooLarge`.
       */
      code: "artifact.tooLarge";
      /**
       * The room the disk has, in bytes.
       */
      availableBytes: number;
    }
  | {
      /**
       * Always `artifact.ingest.capacityExhausted`.
       */
      code: "artifact.ingest.capacityExhausted";
    };
/**
 * Remove one staged artifact or cancel a pending pick with all its contents.
 */
export type SessionAttachmentRemoveRequest =
  | {
      kind: "staged";
      /**
       * The owning session.
       */
      sessionId: SessionId;
      /**
       * The artifact to unstage.
       */
      artifactId: ArtifactId;
    }
  | {
      kind: "pending";
      /**
       * The owning session.
       */
      sessionId: SessionId;
      /**
       * The original add's id for this pick alone.
       */
      clientStagingId: string;
    };

/**
 * What rides with a draft's words, in the shapes a send carries them: the files, the skill picks,
 * the output speed of its turn and the repository its run binds to. A message a Stop or an
 * interrupt returns to the composer brings its own here, so it is sent again whole.
 */
export interface SessionDraftExtras {
  /**
   * Opening addresses retained when failed presses and queue returns share a draft.
   */
  recipients?: SessionMention[];
  /**
   * The exact session names and identities chosen with these words.
   */
  mentions?: SessionMention[];
  /**
   * Relative paths picked in the text, for display only.
   */
  fileMentions?: string[];
  /**
   * Saved bindings picked for this draft. Typed names alone grant nothing.
   */
  agents?: QueuedAgentPick[];
  /**
   * The files, in staging order, by artifact id. A returned message's files stay here as the
   * artifacts they are and go out as the next send's `attachments`.
   */
  attachments?: AttachmentReferenceList;
  /**
   * The skills picked, in the order picked.
   */
  skills?: QueuedSkillPick[];
  /**
   * The output-speed level its turn alone runs at.
   */
  outputSpeedForTurn?: string;
  /**
   * The repository the run its send starts binds to.
   */
  workspaceId?: WorkspaceId;
}
/**
 * A session's unsent draft, whole: the words and what rides with them. A draft the person saved
 * and one a Stop or an interrupt returned read the same. The text has no length limit of its own:
 * a message's limit is the send's to state, so a draft the send would take is never refused here.
 */
export interface SessionDraft {
  /**
   * The words; empty when none are typed.
   */
  text: string;
  /**
   * What rides with the words.
   */
  extras: SessionDraftExtras;
}
/**
 * Saves a session's draft. `draft` is the whole draft and replaces the one held; an empty draft,
 * no words and no extras, clears it, which is what Send does. A save over a draft that changed
 * since `expectedRevision` is refused rather than overwriting it.
 */
export interface SessionDraftUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The child's steer box. Omit for the lead composer.
   */
  childHandle?: ChildHandle;
  /**
   * The whole draft; an empty one clears it.
   */
  draft: SessionDraft;
  /**
   * The draft revision the save was typed over; 0 when no draft was ever held.
   */
  expectedRevision: number;
}
/**
 * The draft's new revision and when the daemon stored it.
 */
export interface SessionDraftUpdateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The draft's new revision.
   */
  revision: number;
  /**
   * When the draft was stored.
   */
  updatedAt: WireInstant;
}
/**
 * `session.draft.subscribe`: follows a session's draft, the draft held now and again after each
 * change.
 */
export interface SessionDraftSubscribeRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The child's steer box. Omit for the lead composer.
   */
  childHandle?: ChildHandle;
}
/**
 * A session's draft as the daemon holds it, with its revision: an empty draft at revision 0
 * before any draft was held.
 */
export interface HeldSessionDraft {
  /**
   * Revision before the uninterrupted run of prepends, cleared on a whole-draft save.
   */
  returnBaseRevision?: number;
  /**
   * A committed undelivered Edit at the front of this revision.
   */
  editedQueueItemId?: QueueItemId;
  /**
   * Earlier Edits whose skill spellings can still be held by the originating composer.
   * Oldest first, within the same uninterrupted set of returns as the front message.
   */
  earlierEditedQueueItemIds?: QueueItemId[];
  /**
   * Files of messages handed back to this draft, resolved alongside the staged set on session.read.
   */
  returnedAttachments?: MessageAttachmentSummary[];
  /**
   * The draft, whole.
   */
  draft: SessionDraft;
  /**
   * Its revision.
   */
  revision: number;
}
/**
 * One staged file as the daemon holds it. Every member is what the daemon found in the bytes it
 * copied, never what the caller declared: the name it stored the file under, the media type it
 * read from the bytes, and the size it measured.
 */
export interface SessionAttachmentSummary {
  /**
   * The staged file's artifact.
   */
  artifactId: ArtifactId;
  /**
   * The name the daemon stored it under.
   */
  fileName: string;
  /**
   * The media type read from its bytes.
   */
  mimeType: string;
  /**
   * Its size in bytes, as measured.
   */
  sizeBytes: number;
  /**
   * Number of annotations on a picture sent from Preview.
   */
  markCount?: number;
}
/**
 * Identifies one content in a resource without retaining its address or bytes in the draft.
 */
export interface SessionResourcePart {
  /**
   * Original zero-based position in the server's answer.
   */
  index: number;
  /**
   * Opaque identity of this selection and content.
   */
  digest: Sha256Hex;
  /**
   * The actual length of this content, independent of the advertised resource size.
   */
  sizeBytes: number;
}
/**
 * Stages files for the next message. The count is not limited here: a pick over the message's
 * limit stages as many as fit and refuses each of the rest by name; an empty list is refused.
 */
export interface SessionAttachmentAddRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The things to stage; at least one.
   *
   * @minItems 1
   */
  items: [SessionAttachmentItem, ...SessionAttachmentItem[]];
}
/**
 * One item the daemon did not stage, by the name the refusal line shows.
 */
export interface SessionAttachmentRefusal {
  /**
   * The client's id for the item.
   */
  clientStagingId: string;
  /**
   * The name the refusal line shows.
   */
  name: string;
  /**
   * Present for a single refused content of a successful resource read.
   */
  part?: SessionResourcePart;
  /**
   * Why it was not staged.
   */
  cause: SessionAttachmentRefusalCause;
}
/**
 * One file staged for a requested item. A resource can yield several files under the same id.
 */
export interface StagedSessionAttachment {
  /**
   * The client's id for the item.
   */
  clientStagingId: string;
  /**
   * The artifact holding this file.
   */
  artifactId: ArtifactId;
}
/**
 * The session's staged set after the add and the outcome of this request alone.
 */
export interface SessionAttachmentAddResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * All files currently staged in the session.
   */
  attachments: SessionAttachmentSummary[];
  /**
   * This request's files, including earlier copies on retry, in item and resource content order.
   */
  staged: StagedSessionAttachment[];
  /**
   * This request's refused items or resource contents.
   */
  refused: SessionAttachmentRefusal[];
}
/**
 * The whole staged set left after the removal.
 */
export interface SessionAttachmentRemoveResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The staged set.
   */
  attachments: SessionAttachmentSummary[];
}
/**
 * One box to cover, in the picture's own pixels from its top-left corner; never empty.
 */
export interface SessionAttachmentCoverBox {
  /**
   * The left edge.
   */
  x: number;
  /**
   * The top edge.
   */
  y: number;
  /**
   * The width; at least one.
   */
  width: number;
  /**
   * The height; at least one.
   */
  height: number;
}
/**
 * Covers parts of a staged picture before Send. The daemon draws the boxes into the pixels, stores
 * the covered copy as a new artifact that takes the old one's place in the staged set, and deletes
 * the uncovered copy, so the provider only ever receives the covered picture. A picture already
 * sent cannot be covered; an empty box list is refused.
 */
export interface SessionAttachmentCoverRequest {
  /**
   * The staged picture.
   */
  attachmentId: ArtifactId;
  /**
   * The boxes to cover; at least one.
   *
   * @minItems 1
   */
  boxes: [SessionAttachmentCoverBox, ...SessionAttachmentCoverBox[]];
}
/**
 * The covered copy, which is now the staged attachment.
 */
export interface SessionAttachmentCoverResponse {
  /**
   * The covered copy.
   */
  attachment: SessionAttachmentSummary;
}
/**
 * A second preview of the same pick with the boxes permanently drawn into its pixels.
 */
export interface SessionAttachmentPreviewCover {
  /**
   * The preview's digest. A changed source cannot be covered using stale coordinates.
   */
  digest: string;
  /**
   * Boxes in oriented picture pixels.
   *
   * @minItems 1
   */
  boxes: [SessionAttachmentCoverBox, ...SessionAttachmentCoverBox[]];
}
/**
 * Preview a local file in a draft before a session exists. Never writes to the picked file.
 */
export interface SessionAttachmentPreviewRequest {
  /**
   * Only a caller on this machine can name a file on it.
   */
  path: string;
  /**
   * Start of a text or binary file window. Pictures and PDF previews always begin at zero.
   */
  offset?: number;
  /**
   * When present, return only the covered picture.
   */
  cover?: SessionAttachmentPreviewCover;
}
/**
 * An ordered part of a picture, or a single window of a file. An empty file sends one empty window.
 */
export interface SessionAttachmentPreviewChunk {
  /**
   * Media type of the pick.
   */
  mimeType: string;
  /**
   * Total preview bytes. A PDF sends only the first page's picture.
   */
  sizeBytes: number;
  /**
   * Identifies these bytes on a subsequent cover.
   */
  digest: string;
  /**
   * The oriented pixel dimensions, used to map a drag to the worker's coordinate system.
   */
  naturalSize?: ArtifactPictureSize;
  /**
   * A PDF's page count when its first page was drawn.
   */
  pageCount?: number;
  /**
   * The next bytes, starting at the end of the preceding part.
   */
  bytes: Uint8Array;
}

export { validateSessionAttachmentSummary } from "../checks/session/draft.js";

/** The methods of {@link SESSION_DRAFT_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionDraftMethodDescriptors {
  readonly "session.draft.update": {
    readonly method: "session.draft.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.draft.subscribe": {
    readonly method: "session.draft.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.attachment.preview": {
    readonly method: "session.attachment.preview";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.attachment.add": {
    readonly method: "session.attachment.add";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.attachment.remove": {
    readonly method: "session.attachment.remove";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.attachment.cover": {
    readonly method: "session.attachment.cover";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_DRAFT_METHOD_DESCRIPTORS}. */
export interface SessionDraftMethodTypes {
  readonly "session.draft.update": {
    readonly params: SessionDraftUpdateRequest;
    readonly result: SessionDraftUpdateResponse;
  };
  readonly "session.draft.subscribe": {
    readonly params: SessionDraftSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: HeldSessionDraft;
  };
  readonly "session.attachment.preview": {
    readonly params: SessionAttachmentPreviewRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: SessionAttachmentPreviewChunk;
  };
  readonly "session.attachment.add": {
    readonly params: SessionAttachmentAddRequest;
    readonly result: SessionAttachmentAddResponse;
  };
  readonly "session.attachment.remove": {
    readonly params: SessionAttachmentRemoveRequest;
    readonly result: SessionAttachmentRemoveResponse;
  };
  readonly "session.attachment.cover": {
    readonly params: SessionAttachmentCoverRequest;
    readonly result: SessionAttachmentCoverResponse;
  };
}
/** The composer store's methods, each with its types. */
export const SESSION_DRAFT_METHOD_DESCRIPTORS: SessionDraftMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.draft.update": /* @__PURE__ */ Object.freeze({
      method: "session.draft.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.draft.subscribe": /* @__PURE__ */ Object.freeze({
      method: "session.draft.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.attachment.preview": /* @__PURE__ */ Object.freeze({
      method: "session.attachment.preview",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.attachment.add": /* @__PURE__ */ Object.freeze({
      method: "session.attachment.add",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.attachment.remove": /* @__PURE__ */ Object.freeze({
      method: "session.attachment.remove",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.attachment.cover": /* @__PURE__ */ Object.freeze({
      method: "session.attachment.cover",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
