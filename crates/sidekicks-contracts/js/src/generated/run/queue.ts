// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The message queue: every message the person sends waits here until the agent takes it at its next step. Also the `agent.queueItem.*` event payloads and the frame `agent.queueItem.subscribe` sends.

import type { AgentDefinitionCallForm, AgentDefinitionId } from "../agent/definition.js";
import type { ChildHandle } from "../agent/tree.js";
import type {
  AttachmentReferenceList,
  MessageAttachmentSummary,
} from "../artifacts/attachment-reference.js";
import type { ArtifactId } from "../artifacts/id.js";
import type { CloudTaskLink } from "../cloud.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { WslPlace } from "../place.js";
import type { PlanId } from "../plan.js";
import type { CompactionNotApplied } from "../provider/driver/compaction.js";
import type { ProviderId } from "../provider/id.js";
import type { QuestionId } from "../question.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { WorkspaceId } from "../repo/mount.js";
import type {
  PermissionLevel,
  SessionMode,
  SessionReviewTarget,
} from "../session/controls/methods.js";
import type { EventCursor, SessionId } from "../session/id.js";
import type { DeviceId } from "../trust-statement.js";
import type { RunId } from "./id.js";

/**
 * The refusal of a send while the daemon cannot store the queue: nothing is queued, and the
 * send can be made again once the store is back.
 */
export const AGENT_QUEUE_ITEM_PERSISTENCE_UNAVAILABLE_CODE =
  "agent.queueItem.persistenceUnavailable" as const;

/**
 * The refusal of a send whose session's lead run started, ended or was continued between
 * each read and the write that sends into it, every time the daemon tried: nothing is queued.
 */
export const AGENT_QUEUE_ITEM_RUN_CHANGED_CODE = "agent.queueItem.runChanged" as const;

/**
 * The refusal of a change naming a queue item the queue does not hold: an id it never stored,
 * an item of another session, or one of another queue than the change names.
 */
export const AGENT_QUEUE_ITEM_NOT_FOUND_CODE = "agent.queueItem.notFound" as const;

/**
 * The refusal of a change to a waiting message the agent has already taken, the provider
 * did not give back or the provider refused and handed back, a retry in other words than
 * its own, an edit of a queued review, of a queued compaction or of a plan message, the
 * cancel of a hand-off's seed, a review's, a compaction's or a plan message's retry carrying
 * a message's extras, or a reorder whose list is not exactly the waiting items.
 */
export const AGENT_QUEUE_ITEM_CHANGE_REFUSED_CODE = "agent.queueItem.changeRefused" as const;

/**
 * The refusal of a send whose session's provider the daemon stopped restarting and whose
 * start for the send ended again: nothing is queued.
 */
export const PROVIDER_PROCESS_ENDED_CODE = "provider.process.ended" as const;

/**
 * Identifies one queued message.
 */
export type QueueItemId = string & { readonly __brand: "QueueItemId" };
/**
 * Where a queued message stands: waiting, sent to the run, replaced, canceled, never sent, or
 * handed back to the person as a failed send.
 */
export type QueueItemState =
  | "queued"
  | "admitted"
  | "superseded"
  | "canceled"
  | "notDelivered"
  | "handedBack";
/**
 * Why a waiting item's delivery failed, as a closed cause its row words for itself.
 */
export type QueueItemDeliveryFailureCause =
  | "startFailed"
  | "continueFailed"
  | "handFailed"
  | "notReturned"
  | "runStopped"
  | "compactionCallFailed"
  | "providerRecordUnreadable";
/**
 * Why a taken message was never delivered, tagged on `kind`: it waited past the daemon's own
 * delivery timeout, its delivery failed outright, the person's own `UserPromptSubmit` hook
 * refused it after the provider was handed it, with the hook's words where it gave any, or a held
 * compaction was refused or failed, as the compaction's own answer says it. Either way it can be
 * sent again.
 */
export type QueueItemNotDeliveredReason =
  | {
      kind: "timedOut";
    }
  | {
      kind: "failed";
      /**
       * Why it failed.
       */
      cause: QueueItemDeliveryFailureCause;
      /**
       * The provider's own words for the failure, unchanged, where it gave any.
       */
      providerFailureDetail?: string;
    }
  | {
      kind: "refusedByHook";
      /**
       * The hook's own answer, absent where it gave none.
       */
      words?: string;
    }
  | {
      kind: "notCompacted";
      /**
       * Its refusal or failure, with the provider's words where it gave any.
       */
      compaction: CompactionNotApplied;
    };
/**
 * Why the provider refused a message, which goes back to the person as a failed send with its
 * words and its files, tagged on `kind`: its turn could not fit the context window even after
 * compaction, so the turn was cut back out of the conversation, or the message alone is longer
 * than the provider takes in one message, with the provider's own limit.
 */
export type QueueItemHandBackReason =
  | {
      kind: "contextWindowExceeded";
    }
  | {
      kind: "cutWithEarlierTooLongTurn";
    }
  | {
      kind: "messageTooLarge";
      /**
       * The provider's limit and the message's length, from the provider's refusal.
       */
      length: SessionMessageTooLargeDetails;
    };
/**
 * What a plan message is for: building the plan in its own session, or seeding the fresh session
 * a plan was handed to as its first turn.
 */
export type PlanMessageKind = "build" | "seed";
/**
 * The queued item, as a send, a child's steer or a review's start answers, and, when a send
 * again under the same key answers one whose delivery failed, the daemon's reason, or one the
 * provider refused, why.
 */
export type AgentQueueItemCreateResponse =
  | {
      state: "queued";
      /**
       * The item.
       */
      queueItemId: QueueItemId;
      /**
       * When it was queued.
       */
      createdAt: WireInstant;
      /**
       * Only a not-delivered item carries a reason.
       */
      notDeliveredReason?: never;
      /**
       * Only a handed-back item carries why.
       */
      handedBackReason?: never;
    }
  | {
      state: "admitted";
      /**
       * The item.
       */
      queueItemId: QueueItemId;
      /**
       * When it was queued.
       */
      createdAt: WireInstant;
      /**
       * Only a not-delivered item carries a reason.
       */
      notDeliveredReason?: never;
      /**
       * Only a handed-back item carries why.
       */
      handedBackReason?: never;
    }
  | {
      state: "superseded";
      /**
       * The item.
       */
      queueItemId: QueueItemId;
      /**
       * When it was queued.
       */
      createdAt: WireInstant;
      /**
       * Only a not-delivered item carries a reason.
       */
      notDeliveredReason?: never;
      /**
       * Only a handed-back item carries why.
       */
      handedBackReason?: never;
    }
  | {
      state: "canceled";
      /**
       * The item.
       */
      queueItemId: QueueItemId;
      /**
       * When it was queued.
       */
      createdAt: WireInstant;
      /**
       * Only a not-delivered item carries a reason.
       */
      notDeliveredReason?: never;
      /**
       * Only a handed-back item carries why.
       */
      handedBackReason?: never;
    }
  | {
      state: "notDelivered";
      /**
       * The item.
       */
      queueItemId: QueueItemId;
      /**
       * When it was queued.
       */
      createdAt: WireInstant;
      /**
       * Why it was never delivered.
       */
      notDeliveredReason: QueueItemNotDeliveredReason;
      /**
       * Only a handed-back item carries why.
       */
      handedBackReason?: never;
    }
  | {
      state: "handedBack";
      /**
       * The item.
       */
      queueItemId: QueueItemId;
      /**
       * When it was queued.
       */
      createdAt: WireInstant;
      /**
       * Only a not-delivered item carries a reason.
       */
      notDeliveredReason?: never;
      /**
       * Why the provider refused it.
       */
      handedBackReason: QueueItemHandBackReason;
    };
/**
 * One queue item as a pending row draws it, tagged on `kind`: a message the person sent, the
 * provider's own review queued as the session's next item, the person's compaction held behind a
 * running turn, or a message the daemon sent for a plan's verdict; each also tagged on `state`.
 */
export type QueueItemSummary =
  | ((
      | {
          state: "queued";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The words; blank on a message of files alone.
           */
          content: string;
          /**
           * The exact session names and identities chosen with these words.
           */
          mentions?: SessionMention[];
          /**
           * Relative paths picked in the text, for display only.
           */
          fileMentions?: string[];
          /**
           * A waiting message can still be edited with its original, unused selection.
           */
          agents?: QueuedAgentPick[];
          /**
           * The person's original skill picks, in composer order.
           */
          skills?: QueuedSkillPick[];
          /**
           * The speed selected for this message alone.
           */
          outputSpeedForTurn?: string;
          /**
           * The workspace selected for the turn.
           */
          workspaceId?: WorkspaceId;
          /**
           * Each of the message's files in staging order as the daemon holds it, or marked where its
           * stored copy no longer reads.
           */
          attachments?: MessageAttachmentSummary[];
          /**
           * The child whose queue holds it; absent on the lead's.
           */
          childHandle?: ChildHandle;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "admitted";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The words; blank on a message of files alone.
           */
          content: string;
          /**
           * The exact session names and identities chosen with these words.
           */
          mentions?: SessionMention[];
          /**
           * Relative paths picked in the text, for display only.
           */
          fileMentions?: string[];
          /**
           * A waiting message can still be edited with its original, unused selection.
           */
          agents?: QueuedAgentPick[];
          /**
           * The person's original skill picks, in composer order.
           */
          skills?: QueuedSkillPick[];
          /**
           * The speed selected for this message alone.
           */
          outputSpeedForTurn?: string;
          /**
           * The workspace selected for the turn.
           */
          workspaceId?: WorkspaceId;
          /**
           * Each of the message's files in staging order as the daemon holds it, or marked where its
           * stored copy no longer reads.
           */
          attachments?: MessageAttachmentSummary[];
          /**
           * The child whose queue holds it; absent on the lead's.
           */
          childHandle?: ChildHandle;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "superseded";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The words; blank on a message of files alone.
           */
          content: string;
          /**
           * The exact session names and identities chosen with these words.
           */
          mentions?: SessionMention[];
          /**
           * Relative paths picked in the text, for display only.
           */
          fileMentions?: string[];
          /**
           * A waiting message can still be edited with its original, unused selection.
           */
          agents?: QueuedAgentPick[];
          /**
           * The person's original skill picks, in composer order.
           */
          skills?: QueuedSkillPick[];
          /**
           * The speed selected for this message alone.
           */
          outputSpeedForTurn?: string;
          /**
           * The workspace selected for the turn.
           */
          workspaceId?: WorkspaceId;
          /**
           * Each of the message's files in staging order as the daemon holds it, or marked where its
           * stored copy no longer reads.
           */
          attachments?: MessageAttachmentSummary[];
          /**
           * The child whose queue holds it; absent on the lead's.
           */
          childHandle?: ChildHandle;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "canceled";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The words; blank on a message of files alone.
           */
          content: string;
          /**
           * The exact session names and identities chosen with these words.
           */
          mentions?: SessionMention[];
          /**
           * Relative paths picked in the text, for display only.
           */
          fileMentions?: string[];
          /**
           * A waiting message can still be edited with its original, unused selection.
           */
          agents?: QueuedAgentPick[];
          /**
           * The person's original skill picks, in composer order.
           */
          skills?: QueuedSkillPick[];
          /**
           * The speed selected for this message alone.
           */
          outputSpeedForTurn?: string;
          /**
           * The workspace selected for the turn.
           */
          workspaceId?: WorkspaceId;
          /**
           * Each of the message's files in staging order as the daemon holds it, or marked where its
           * stored copy no longer reads.
           */
          attachments?: MessageAttachmentSummary[];
          /**
           * The child whose queue holds it; absent on the lead's.
           */
          childHandle?: ChildHandle;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "notDelivered";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The words; blank on a message of files alone.
           */
          content: string;
          /**
           * The exact session names and identities chosen with these words.
           */
          mentions?: SessionMention[];
          /**
           * Relative paths picked in the text, for display only.
           */
          fileMentions?: string[];
          /**
           * A waiting message can still be edited with its original, unused selection.
           */
          agents?: QueuedAgentPick[];
          /**
           * The person's original skill picks, in composer order.
           */
          skills?: QueuedSkillPick[];
          /**
           * The speed selected for this message alone.
           */
          outputSpeedForTurn?: string;
          /**
           * The workspace selected for the turn.
           */
          workspaceId?: WorkspaceId;
          /**
           * Each of the message's files in staging order as the daemon holds it, or marked where its
           * stored copy no longer reads.
           */
          attachments?: MessageAttachmentSummary[];
          /**
           * The child whose queue holds it; absent on the lead's.
           */
          childHandle?: ChildHandle;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Why it was never delivered.
           */
          notDeliveredReason: QueueItemNotDeliveredReason;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "handedBack";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The words; blank on a message of files alone.
           */
          content: string;
          /**
           * The exact session names and identities chosen with these words.
           */
          mentions?: SessionMention[];
          /**
           * Relative paths picked in the text, for display only.
           */
          fileMentions?: string[];
          /**
           * A waiting message can still be edited with its original, unused selection.
           */
          agents?: QueuedAgentPick[];
          /**
           * The person's original skill picks, in composer order.
           */
          skills?: QueuedSkillPick[];
          /**
           * The speed selected for this message alone.
           */
          outputSpeedForTurn?: string;
          /**
           * The workspace selected for the turn.
           */
          workspaceId?: WorkspaceId;
          /**
           * Each of the message's files in staging order as the daemon holds it, or marked where its
           * stored copy no longer reads.
           */
          attachments?: MessageAttachmentSummary[];
          /**
           * The child whose queue holds it; absent on the lead's.
           */
          childHandle?: ChildHandle;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Why the provider refused it.
           */
          handedBackReason: QueueItemHandBackReason;
        }
    ) & {
      kind: "message";
    })
  | ((
      | {
          state: "queued";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * What the review covers.
           */
          target: SessionReviewTarget;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "admitted";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * What the review covers.
           */
          target: SessionReviewTarget;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "superseded";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * What the review covers.
           */
          target: SessionReviewTarget;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "canceled";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * What the review covers.
           */
          target: SessionReviewTarget;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "notDelivered";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * What the review covers.
           */
          target: SessionReviewTarget;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Why it was never delivered.
           */
          notDeliveredReason: QueueItemNotDeliveredReason;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "handedBack";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * What the review covers.
           */
          target: SessionReviewTarget;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Why the provider refused it.
           */
          handedBackReason: QueueItemHandBackReason;
        }
    ) & {
      kind: "review";
    })
  | ((
      | {
          state: "queued";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * Whether the daemon is asking the provider for it now, which no removal, reorder or edit
           * takes; `false` on every state but `queued`.
           */
          isCompacting: boolean;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "admitted";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * Whether the daemon is asking the provider for it now, which no removal, reorder or edit
           * takes; `false` on every state but `queued`.
           */
          isCompacting: boolean;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "superseded";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * Whether the daemon is asking the provider for it now, which no removal, reorder or edit
           * takes; `false` on every state but `queued`.
           */
          isCompacting: boolean;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "canceled";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * Whether the daemon is asking the provider for it now, which no removal, reorder or edit
           * takes; `false` on every state but `queued`.
           */
          isCompacting: boolean;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "notDelivered";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * Whether the daemon is asking the provider for it now, which no removal, reorder or edit
           * takes; `false` on every state but `queued`.
           */
          isCompacting: boolean;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Why it was never delivered.
           */
          notDeliveredReason: QueueItemNotDeliveredReason;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "handedBack";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * Whether the daemon is asking the provider for it now, which no removal, reorder or edit
           * takes; `false` on every state but `queued`.
           */
          isCompacting: boolean;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Why the provider refused it.
           */
          handedBackReason: QueueItemHandBackReason;
        }
    ) & {
      kind: "compaction";
    })
  | ((
      | {
          state: "queued";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The transcript label to send on retry, without the provider's instructions.
           */
          content: string;
          /**
           * The plan it carries out.
           */
          planMessage: PlanMessage;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "admitted";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The transcript label to send on retry, without the provider's instructions.
           */
          content: string;
          /**
           * The plan it carries out.
           */
          planMessage: PlanMessage;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "superseded";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The transcript label to send on retry, without the provider's instructions.
           */
          content: string;
          /**
           * The plan it carries out.
           */
          planMessage: PlanMessage;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "canceled";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The transcript label to send on retry, without the provider's instructions.
           */
          content: string;
          /**
           * The plan it carries out.
           */
          planMessage: PlanMessage;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "notDelivered";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The transcript label to send on retry, without the provider's instructions.
           */
          content: string;
          /**
           * The plan it carries out.
           */
          planMessage: PlanMessage;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Why it was never delivered.
           */
          notDeliveredReason: QueueItemNotDeliveredReason;
          /**
           * Only a handed-back item carries why.
           */
          handedBackReason?: never;
        }
      | {
          state: "handedBack";
          /**
           * The item.
           */
          id: QueueItemId;
          /**
           * The client's send key in this session, absent on daemon sends.
           */
          clientIdempotencyKey?: string;
          /**
           * Its place in its queue's order, lowest first.
           */
          position: number;
          /**
           * The transcript label to send on retry, without the provider's instructions.
           */
          content: string;
          /**
           * The plan it carries out.
           */
          planMessage: PlanMessage;
          /**
           * Whether `Send now` marked it and no later order moved it off first place.
           */
          isSentNow: boolean;
          /**
           * When it was queued.
           */
          createdAt: WireInstant;
          /**
           * When it last changed.
           */
          updatedAt: WireInstant;
          /**
           * Only a not-delivered item carries a reason.
           */
          notDeliveredReason?: never;
          /**
           * Why the provider refused it.
           */
          handedBackReason: QueueItemHandBackReason;
        }
    ) & {
      kind: "planMessage";
    });
/**
 * Why a change to a waiting message was refused.
 */
export type AgentQueueItemChangeRefusedReason =
  | "alreadyTaken"
  | "notDelivered"
  | "handedBack"
  | "orderMismatch"
  | "reviewItem"
  | "compactionItem"
  | "planMessage"
  | "handOffSeed"
  | "retryExtras";

/**
 * A live session mentioned by the person, preserving its spelling through later name changes.
 */
export interface SessionMention {
  /**
   * The session to link to.
   */
  sessionId: SessionId;
  /**
   * The exact @name, including a distinguishing id when names coincide.
   */
  text: string;
}
/**
 * A choice from the saved agent list. Matching text alone cannot create one.
 */
export interface QueuedAgentPick {
  /**
   * The definition the person selected.
   */
  definitionId: AgentDefinitionId;
  /**
   * The selected revision, invalidated on any edit.
   */
  updatedAt: WireInstant;
  /**
   * The provider whose composer offered the target.
   */
  callerProvider: ProviderId;
  /**
   * The exact binding and spelling at the time of the choice.
   */
  form: AgentDefinitionCallForm;
}
/**
 * One skill a send picked: its front-matter name and its folder, as `skill.list` gives them. A
 * provider that takes a skill as its own input item receives the `SKILL.md` path its own skill
 * list gives for that name in that folder.
 */
export interface QueuedSkillPick {
  /**
   * The skill's front-matter name.
   */
  name: string;
  /**
   * The skill's folder.
   */
  folderPath: string;
  /**
   * The distribution that owns the selected folder. Shared files have no distribution.
   */
  place?: WslPlace;
}
/**
 * The destination a draft confirmed. An omitted control must still match its activation value.
 */
export interface FirstSendDestination {
  /**
   * The lead binding event returned by session creation.
   */
  leadSequence: number;
  /**
   * Only the switch accepted for this draft's own edit may be pending.
   */
  pendingSwitchId?: string;
  /**
   * The access the person explicitly selected.
   */
  permissionLevel?: PermissionLevel;
  /**
   * The mode the person explicitly selected.
   */
  sessionMode?: SessionMode;
}
/**
 * The newest turn of the current lead, guarded against a new turn or a conversation cut.
 */
export interface LeadTurnRetry {
  /**
   * The lead that took the person's messages.
   */
  runId: RunId;
  /**
   * The version on the failure or the held turn.
   */
  expectedRunVersion: number;
}
/**
 * Sends one message to the lead, whether a turn is running or not (`agent.queueItem.create`). A
 * message holds words or at least one file: its `content` is blank only beside a file.
 */
export interface AgentQueueItemCreateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Retry this failed lead turn. Only the same words, files, skills, repository and speed
   * are accepted, except for the standard speed offered after a flex failure.
   */
  retryTurn?: LeadTurnRetry;
  /**
   * For the draft's own first message, checked in the write that accepts it.
   */
  firstSend?: FirstSendDestination;
  /**
   * Another session to deliver to instead; the message arrives there as its own row.
   */
  to?: SessionMention;
  /**
   * Sessions mentioned in the words, apart from the addressee.
   */
  mentions?: SessionMention[];
  /**
   * Relative paths picked in the text, for display only.
   */
  fileMentions?: string[];
  /**
   * Explicit cross-provider choices from the person's composer for this submission only.
   */
  agents?: QueuedAgentPick[];
  /**
   * Binds the run a send starts to its repository.
   */
  workspaceId?: WorkspaceId;
  /**
   * A send again under the same key answers what the first saved. A retry's key is the failed
   * message's id, so a second press answers as the first did.
   */
  clientIdempotencyKey: string;
  /**
   * The words; blank only where `attachments` holds a file.
   */
  content: string;
  /**
   * The message's files in staging order; one the daemon cannot deliver stays, marked.
   */
  attachments?: AttachmentReferenceList;
  /**
   * Each skill picked from the composer's `/` and `$` list, in the order picked. The daemon
   * refuses a pick the provider's own skill list, where it keeps one, does not name in that
   * folder.
   */
  skills?: QueuedSkillPick[];
  /**
   * Edits this waiting message in place: it keeps its place and the old item reads
   * `superseded`. Naming a message not delivered, with its own words, is a retry that queues
   * its words and files again as a new message at the queue's end. Naming a review not
   * delivered queues the same review, the words unread, and naming a plan message not delivered,
   * with its own words, queues the same plan message; carrying `attachments`, `skills`,
   * `answersQuestionId` or `outputSpeedForTurn` beside either is refused
   * `agent.queueItem.changeRefused`, `retryExtras`.
   */
  replacesQueueItemId?: QueueItemId;
  /**
   * The question this send answers, one the agent does not wait for; the daemon copies it onto
   * the `user.message.sent` row it writes, which marks the question answered.
   */
  answersQuestionId?: QuestionId;
  /**
   * Exact options picked for a queued answer. The message alone carries free text.
   *
   * @minItems 1
   */
  pickedLabels?: [string, ...string[]];
  /**
   * The output-speed level this send's turn alone runs at, the agent's own level staying as it
   * is: `Use standard` after a turn failed for want of flex capacity sends the standard level.
   */
  outputSpeedForTurn?: string;
}
/**
 * The plan a daemon-sent message carries out: the plan, what the message is for, and, on a seed,
 * the planning session it came from.
 */
export interface PlanMessage {
  /**
   * The plan.
   */
  planId: PlanId;
  /**
   * What the message is for.
   */
  kind: PlanMessageKind;
  /**
   * The fresh session's copy of the plan, before rewriting it for the provider.
   */
  seedArtifactId?: ArtifactId;
  /**
   * The planning session, on a seed.
   */
  sourceSessionId?: SessionId;
}
/**
 * One held answer in the person's message. Its prompt stays visible when the question
 * has left the loaded window. The answer itself lives only in the message.
 */
export interface QuestionAnswerPage {
  /**
   * The question as asked.
   */
  prompt: string;
  /**
   * Newlines within this answer, excluding the separator between answers.
   */
  lineBreaks: number;
}
/**
 * The `user.message.sent` payload: the person's message as a transcript row, written when the
 * daemon accepts the send. `origin` marks the words a voice call heard, `answers_question_id` is
 * the answered mark of the question a message answers, `plan_message` marks a message the daemon
 * sent for a plan's verdict, and `cloud_task` marks a message sent to the provider's cloud.
 */
export interface UserMessageSentPayload {
  /**
   * Files in staging order, with enough information to draw the row without opening each file.
   */
  attachments?: MessageAttachmentSummary[];
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The session names that resolved when the person sent these words.
   */
  mentions?: SessionMention[];
  /**
   * Relative paths picked in the text, for display only.
   */
  fileMentions?: string[];
  /**
   * Identity of a prompt read from native history, without exposing its original id.
   */
  providerPromptDigest?: Sha256Hex;
  /**
   * The queued message, where the send went through the queue.
   */
  queueItemId?: QueueItemId;
  /**
   * The client's queue send key in this session, absent on daemon sends and unqueued answers.
   */
  clientIdempotencyKey?: string;
  /**
   * The run it was sent toward.
   */
  runId?: RunId;
  /**
   * Repeats the envelope's actor.
   */
  actor: string;
  /**
   * The device that sent it.
   */
  deviceId?: DeviceId;
  /**
   * The words; blank on a message of files alone.
   */
  message: string;
  /**
   * What the message reads as wherever its first words stand: its first words, or for a
   * message of files alone what it carries and how many, such as `Attached image`.
   */
  firstWords: string;
  /**
   * Where the words came from when no one typed them.
   */
  origin?: "voice";
  /**
   * The question it answers; absent on every other message.
   */
  answersQuestionId?: QuestionId;
  /**
   * Exact options picked for a queued answer. The message alone carries free text.
   *
   * @minItems 1
   */
  pickedLabels?: [string, ...string[]];
  /**
   * The prompts that belong with a held answer. Queued answers quote them in their words.
   */
  answerPages?: QuestionAnswerPage[];
  /**
   * The plan it carries out, on a message the daemon sent for a plan's verdict; absent on every
   * other message.
   */
  planMessage?: PlanMessage;
  /**
   * A cloud prompt the agent never received. Only the submitting session
   * retains the work and its account. A fork retains just the origin.
   */
  cloudTask?: CloudTaskLink;
}
/**
 * The `user.message.moved` payload: a message the person sent waits now for `run_id`, not the run
 * its `user.message.sent` names, so its row takes that run and that run's standing at the move.
 */
export interface UserMessageMovedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The message's queue item, which its `user.message.sent` names.
   */
  queueItemId: QueueItemId;
  /**
   * The run that holds it now.
   */
  runId: RunId;
}
/**
 * The `agent.queueItem.created` payload: a message entered the queue. The words stay on
 * `user.message.sent`.
 */
export interface AgentQueueItemCreatedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * The state the item entered.
   */
  state: "queued";
}
/**
 * The `agent.queueItem.admitted` payload: the run that took the message, which can differ from
 * the run its `user.message.sent` was sent toward.
 */
export interface AgentQueueItemAdmittedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * The state the item entered.
   */
  state: "admitted";
  /**
   * The run that took it.
   */
  runId: RunId;
  /**
   * The child the person addressed when its owning conversation took a relay.
   */
  childRunId?: RunId;
}
/**
 * The `agent.queueItem.superseded` payload: the item that replaced the message.
 */
export interface AgentQueueItemSupersededPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * The state the item entered.
   */
  state: "superseded";
  /**
   * The item that replaced it.
   */
  replacedByQueueItemId: QueueItemId;
}
/**
 * The `agent.queueItem.canceled` payload: the message was removed.
 */
export interface AgentQueueItemCanceledPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * The state the item entered.
   */
  state: "canceled";
}
/**
 * The `agent.queueItem.notDelivered` payload: the message was taken and never delivered, and
 * why.
 */
export interface AgentQueueItemNotDeliveredPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * The state the item entered.
   */
  state: "notDelivered";
  /**
   * Why it was never delivered.
   */
  notDeliveredReason: QueueItemNotDeliveredReason;
}
/**
 * The `agent.queueItem.handedBack` payload: the provider refused the message, which goes back
 * to the person as a failed send, and why.
 */
export interface AgentQueueItemHandedBackPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * The state the item entered.
   */
  state: "handedBack";
  /**
   * The message's transcript run, including a helper's own run inside its parent.
   */
  runId?: RunId;
  /**
   * The queue that receives the returned words, absent on the lead's queue.
   */
  childHandle?: ChildHandle;
  /**
   * Why it was handed back.
   */
  handedBackReason: QueueItemHandBackReason;
}
/**
 * Reads a queue, the lead's or, with `childHandle`, a child's, in the daemon's order
 * (`agent.queueItem.list`): the items in `state` when it is given, else every item waiting or not
 * delivered.
 */
export interface AgentQueueItemListRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Instead of a queue, read the messages of this held or failed turn in prompt order.
   * Empty if it is no longer current. Takes neither a child nor a state.
   */
  retryTurn?: LeadTurnRetry;
  /**
   * The child whose queue to read; absent for the lead's.
   */
  childHandle?: ChildHandle;
  /**
   * The state to read.
   */
  state?: QueueItemState;
}
/**
 * A queue's items in the daemon's order.
 */
export interface AgentQueueItemListResponse {
  /**
   * The items.
   */
  items: QueueItemSummary[];
}
/**
 * One change on a queue's stream: the item as it now stands, and the cursor of the
 * `agent.queueItem.*` event that changed it, or, for a reorder, which no event records, the
 * session's newest cursor when the change went out.
 */
export interface RunQueueStreamChange {
  /**
   * Where the change stands in the session's log.
   */
  cursor: EventCursor;
  /**
   * The item as it now stands.
   */
  item: QueueItemSummary;
}
/**
 * One notify of `agent.queueItem.subscribe`: the queue's changes since the previous frame.
 */
export interface RunQueueStreamFrame {
  /**
   * The changes, oldest first.
   *
   * @minItems 1
   * @maxItems 50
   */
  changes: [RunQueueStreamChange, ...RunQueueStreamChange[]];
}
/**
 * Opens a queue's stream, the lead's or, with `childHandle`, a child's
 * (`agent.queueItem.subscribe`). With `after_cursor`, the stream first sends each item that
 * changed after that cursor and every item still waiting, as it now stands, then follows live;
 * without it, it follows from now.
 */
export interface AgentQueueItemSubscribeRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The child whose queue to follow; absent for the lead's.
   */
  childHandle?: ChildHandle;
  /**
   * The cursor to catch up from.
   */
  afterCursor?: EventCursor;
}
/**
 * Removes a waiting message, from the lead's queue or, with `childHandle`, a child's
 * (`agent.queueItem.cancel`).
 */
export interface AgentQueueItemCancelRequest {
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * Edit an undelivered message by saving its contents in the session draft upon removal.
   */
  returnToDraft: boolean;
  /**
   * The child whose queue holds it; absent for the lead's.
   */
  childHandle?: ChildHandle;
}
/**
 * The canceled message.
 */
export interface AgentQueueItemCancelResponse {
  /**
   * The item.
   */
  queueItemId: QueueItemId;
  /**
   * Always `canceled`.
   */
  state: "canceled";
}
/**
 * Puts a queue's waiting messages in a new order (`agent.queueItem.reorder`): the full order,
 * naming each waiting item once. The daemon refuses a list that does not name exactly the items
 * still waiting, and answers the queue in its new order.
 */
export interface AgentQueueItemReorderRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The child whose queue to reorder; absent for the lead's.
   */
  childHandle?: ChildHandle;
  /**
   * The new order, each waiting item once.
   *
   * @minItems 1
   */
  queueItemIds: [QueueItemId, ...QueueItemId[]];
}
/**
 * The details an `agent.queueItem.changeRefused` refusal carries.
 */
export interface AgentQueueItemChangeRefusedDetails {
  /**
   * Why the change was refused.
   */
  reason: AgentQueueItemChangeRefusedReason;
}
/**
 * The details a `session.message.tooLarge` refusal carries, and the length a message handed back
 * as too large for the provider holds: the provider's limit and the message's length, both in
 * characters as that provider counts them, read from the provider's own refusal.
 */
export interface SessionMessageTooLargeDetails {
  /**
   * The most characters the provider takes in one message.
   */
  limit: number;
  /**
   * The characters the refused message held.
   */
  observed: number;
}
/**
 * The details a `provider.process.ended` refusal carries: the provider whose process ended.
 */
export interface ProviderProcessEndedDetails {
  /**
   * The provider whose process ended.
   */
  provider: ProviderId;
}

export {
  validateAgentQueueItemAdmittedPayload,
  validateAgentQueueItemCanceledPayload,
  validateAgentQueueItemCreatedPayload,
  validateAgentQueueItemHandedBackPayload,
  validateAgentQueueItemNotDeliveredPayload,
  validateAgentQueueItemSupersededPayload,
  validatePlanMessage,
  validatePlanMessageKind,
  validateQuestionAnswerPage,
  validateQueueItemDeliveryFailureCause,
  validateQueueItemHandBackReason,
  validateQueueItemId,
  validateQueueItemNotDeliveredReason,
  validateQueueItemSummary,
  validateQueuedAgentPick,
  validateQueuedSkillPick,
  validateSessionMention,
  validateSessionMessageTooLargeDetails,
  validateUserMessageMovedPayload,
  validateUserMessageSentPayload,
} from "../checks/run/queue.js";
