// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Delivery of messages between sessions and the end of an exchange.

import type { ChangeRequestIdentity } from "../git/hosting.js";
import type { ToolCallId } from "../provider/tool-call.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { RunId } from "../run/id.js";
import type { PermissionLevel } from "./controls/methods.js";
import type { SessionId } from "./id.js";

/**
 * One session's incoming webhook grant. Never a session or a reply address.
 */
export type SessionWebhookId = string & { readonly __brand: "SessionWebhookId" };
/**
 * Distinguishes the kinds of sender even on status updates without a body.
 */
export type SessionMessageOrigin = "hosted" | "terminal" | "remote" | "webhook" | "requestWatch";
/**
 * What a delivery carries into the receiving session.
 */
export type SessionMessageKind =
  | {
      kind: "message";
      /**
       * The sender's words.
       */
      body: string;
      /**
       * The sender's permission level when sent.
       */
      senderLevel: PermissionLevel;
      /**
       * The reply chain the message carries on, oldest first.
       */
      hopChain: string[];
    }
  | {
      kind: "webhook";
      /**
       * One exact event name the person selected.
       */
      event: string;
      /**
       * Untrusted plain text.
       */
      body: string;
      /**
       * An external link, opened only on an explicit press.
       */
      link?: string;
    }
  | {
      kind: "requestUpdate";
      /**
       * The exact linked request even after the session changes branches.
       */
      request: ChangeRequestIdentity;
      /**
       * The watcher's bounded summary of changes.
       */
      body: string;
      /**
       * Binds this event to the hosting viewer, watch and receiving session. Unsent work
       * follows that session's account choice without exposing account IDs in the transcript.
       */
      binding: Sha256Hex;
    }
  | {
      kind: "answer";
      /**
       * The turn's final reply or failure.
       */
      body: string;
    }
  | {
      kind: "taskResult";
      /**
       * The task's status line and result.
       */
      body: string;
    }
  | ((
      | {
          outcome: "deleted";
        }
      | {
          outcome: "notFound";
        }
      | {
          outcome: "finished";
          /**
           * Its answer.
           */
          answer: string;
        }
      | {
          outcome: "needsPerson";
          /**
           * What it is asking the person.
           */
          what: string;
        }
      | {
          outcome: "failed";
          /**
           * The provider's own words where it gave them.
           */
          notice: string;
        }
    ) & {
      kind: "wakeUp";
    })
  | {
      kind: "reminder";
      /**
       * The local time and zone at which the session set it.
       */
      setAt: string;
      /**
       * The local time and zone it was due.
       */
      dueAt: string;
      /**
       * The words the session wrote itself.
       */
      note: string;
    };
/**
 * How an awaited session ended the wait on it.
 */
export type SessionWaitEnd =
  | {
      outcome: "deleted";
    }
  | {
      outcome: "notFound";
    }
  | {
      outcome: "finished";
      /**
       * Its answer.
       */
      answer: string;
    }
  | {
      outcome: "needsPerson";
      /**
       * What it is asking the person.
       */
      what: string;
    }
  | {
      outcome: "failed";
      /**
       * The provider's own words where it gave them.
       */
      notice: string;
    };
/**
 * What the daemon knows of one delivery.
 */
export type SessionMessageState =
  | "queued"
  | "sent"
  | "delivered"
  | "held"
  | "refused"
  | "notDelivered"
  | "replied";

/**
 * A relay's external data. The receiving subscription supplies the source, never the relay.
 */
export interface SessionWebhookEvent {
  /**
   * One exact event name the person selected.
   */
  event: string;
  /**
   * Untrusted plain text.
   */
  body: string;
  /**
   * An external link, opened only on an explicit press.
   */
  link?: string;
}
/**
 * One side of a message's progress. The sender's first event holds the delivery a paused
 * receiver reads back. A receiver sees the words when queued or when taken into a turn.
 */
export interface SessionMessageUpdatedPayload {
  /**
   * The message id, supplied by its provider for an incoming terminal message.
   */
  messageId: string;
  /**
   * The original sender address, interpreted only according to `sender_origin`.
   */
  sourceSessionId: string;
  /**
   * Whether the caller is waiting for an answer.
   */
  waiting: boolean;
  /**
   * Which sender owns this address and whether a reply is possible.
   */
  senderOrigin: SessionMessageOrigin;
  /**
   * A terminal receives the message through the provider's own address.
   */
  isTerminalTarget: boolean;
  /**
   * The receiver's conversation in its original provider home and execution place.
   */
  receiverConversation?: SessionId;
  /**
   * The receiver took this message as the opening of a turn.
   */
  startsTurn: boolean;
  /**
   * The receiving run, retained on the sender for recovery of an unfinished turn.
   */
  receiverRunId?: RunId;
  /**
   * The exact hosted turn opened by peer messages alone, when the driver could verify it.
   */
  receiverTurnNumber?: number;
  /**
   * A terminal provider's own turn identifier, for looking up its answer after restart.
   */
  turnRecord?: string;
  /**
   * The receiving session.
   */
  targetSessionId: SessionId;
  /**
   * The sending session's name at send time.
   */
  sourceName: string;
  /**
   * The receiving session's name at send time.
   */
  targetName: string;
  /**
   * The receiving lead's pause held this submission until resume.
   * A queue alone does not establish the reason for a delay.
   */
  queuedForResume: boolean;
  /**
   * The delivery's current state.
   */
  state: SessionMessageState;
  /**
   * Files staged in the receiver, in order.
   */
  attachments: string[];
  /**
   * The words on their first appearance.
   */
  content?: SessionMessageKind;
  /**
   * The refusal or failure, where the provider gave one.
   */
  reason?: string;
  /**
   * The run on this side of the exchange, when known.
   */
  runId?: RunId;
  /**
   * The sending tool call, on the originating side.
   */
  toolCallId?: ToolCallId;
  /**
   * A composer's send resets the pair even if delivery has to wait for a resume.
   */
  byPerson: boolean;
}
/**
 * A person ended an exchange, written once on each session.
 */
export interface SessionExchangeEndedPayload {
  /**
   * The other session.
   */
  peerSessionId: SessionId;
  /**
   * Its name when interrupted.
   */
  peerName: string;
  /**
   * The messages between the two sessions that were still waiting.
   */
  undeliveredMessageCount: number;
  /**
   * The run interrupted here, absent on an idle session.
   */
  runId?: RunId;
  /**
   * The open turn at the interruption, even when its provider confirms the end later.
   */
  turnNumber?: number;
}

export {
  validateSessionExchangeEndedPayload,
  validateSessionMessageKind,
  validateSessionMessageOrigin,
  validateSessionMessageState,
  validateSessionMessageUpdatedPayload,
} from "../checks/session/messaging.js";
