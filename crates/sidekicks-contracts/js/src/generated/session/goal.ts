// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// An agent's native goal, its commands and the events recording each change.

import type { AgentId } from "../agent/definition.js";
import type { ProviderId } from "../provider/id.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { FirstSendDestination } from "../run/queue.js";
import type { SessionAcknowledgment } from "./controls/methods.js";
import type { SessionId } from "./id.js";

/**
 * Where a goal stands. `complete` and `impossible` are final; a goal's last status is what its row
 * draws. `impossible` comes only from a provider whose judge can rule a goal out, carrying the
 * judge's reason. Clearing is the event `session.goal.cleared`, never a status.
 */
export type SessionGoalStatus =
  | "active"
  | "paused"
  | "blocked"
  | "usageLimited"
  | "budgetLimited"
  | "complete"
  | "impossible";
/**
 * The provider's response to opening or saving an existing objective.
 */
export type SessionGoalEditResult =
  | {
      kind: "draft";
      /**
       * The objective and its original selection.
       */
      draft: SessionGoalEdit;
      /**
       * A read failure leaves the literal reference available to edit.
       */
      summary?: string;
    }
  | {
      kind: "saved";
      /**
       * Its reported status, usage and budget.
       */
      summary: string;
      /**
       * Only opening the editor supplies the draft.
       */
      draft?: never;
    };
/**
 * An explicit goal command that never supplies a new objective.
 */
export type SessionGoalControl = "read" | "pause" | "resume";

/**
 * A goal's condition, as the person wrote it. `text` has no length cap of the app's own; it is
 * not blank and free of NUL, checked as written and never trimmed. Clearing is its own operation,
 * so an update with empty text is refused rather than read as a clear.
 */
export interface SessionGoal {
  /**
   * The condition.
   */
  text: string;
}
/**
 * A provider's editable objective and the selection to recheck before saving it.
 */
export interface SessionGoalEdit {
  /**
   * The full condition, including the contents of a native goal file.
   */
  goal: SessionGoal;
  /**
   * Identifies the original conversation and goal without exposing provider handles.
   */
  revision: Sha256Hex;
}
/**
 * Resolves a manual goal argument or saves a literal edit on the addressed provider.
 */
export interface SessionGoalUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The agent.
   */
  agentId: AgentId;
  /**
   * The provider selected before this command waited for earlier sends.
   */
  expectedProviderId?: ProviderId;
  /**
   * The independent conversation and payer selected at the press.
   */
  bindingRevision?: Sha256Hex;
  /**
   * A draft's first command requires its original lead and controls.
   */
  firstSend?: FirstSendDestination;
  /**
   * The goal.
   */
  goal: SessionGoal;
  /**
   * Present only on save from the native editor. The condition is then literal.
   */
  editRevision?: Sha256Hex;
}
/**
 * Acknowledges an applied change, or supplies the result of an explicit edit.
 */
export interface SessionGoalUpdateResponse {
  /**
   * The addressed session.
   */
  sessionId: SessionId;
  /**
   * Only for a native editor command or its save.
   */
  edit?: SessionGoalEditResult;
}
/**
 * Removes one agent's goal. With no goal set it succeeds, as a provider's own clear does.
 */
export interface SessionGoalClearRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The agent.
   */
  agentId: AgentId;
}
/**
 * Reads or changes the status of one agent's native goal.
 */
export interface SessionGoalControlRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The addressed agent.
   */
  agentId: AgentId;
  /**
   * The provider selected before this command waited for earlier sends.
   */
  expectedProviderId?: ProviderId;
  /**
   * The independent conversation and payer selected at the press.
   */
  bindingRevision?: Sha256Hex;
  /**
   * A draft's first command requires its original lead and controls.
   */
  firstSend?: FirstSendDestination;
  /**
   * The requested operation.
   */
  control: SessionGoalControl;
}
/**
 * The `session.goal.updated` payload: the goal and where it now stands. `reason` is the provider's
 * judge's reason, present exactly when the status is `impossible`.
 */
export interface SessionGoalUpdatedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The agent.
   */
  agentId: AgentId;
  /**
   * The goal.
   */
  goal: SessionGoal;
  /**
   * True for an active update that followed an uncompleted goal of the same agent.
   */
  replaced: boolean;
  /**
   * Where it now stands.
   */
  status: SessionGoalStatus;
  /**
   * The judge's reason, present exactly when the status is `impossible`.
   */
  reason?: string;
}
/**
 * The `session.goal.cleared` payload: whose goal was removed.
 */
export interface SessionGoalClearedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The agent.
   */
  agentId: AgentId;
}

export {
  validateSessionGoal,
  validateSessionGoalClearedPayload,
  validateSessionGoalStatus,
  validateSessionGoalUpdatedPayload,
} from "../checks/session/goal.js";

/** The methods of {@link SESSION_GOAL_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionGoalMethodDescriptors {
  readonly "session.goal.update": {
    readonly method: "session.goal.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.goal.clear": {
    readonly method: "session.goal.clear";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.goal.control": {
    readonly method: "session.goal.control";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_GOAL_METHOD_DESCRIPTORS}. */
export interface SessionGoalMethodTypes {
  readonly "session.goal.update": {
    readonly params: SessionGoalUpdateRequest;
    readonly result: SessionGoalUpdateResponse;
  };
  readonly "session.goal.clear": {
    readonly params: SessionGoalClearRequest;
    readonly result: SessionAcknowledgment;
  };
  readonly "session.goal.control": {
    readonly params: SessionGoalControlRequest;
    readonly result: SessionAcknowledgment;
  };
}
/** The goal methods' wire contract: name, procedure type and types. */
export const SESSION_GOAL_METHOD_DESCRIPTORS: SessionGoalMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.goal.update": /* @__PURE__ */ Object.freeze({
      method: "session.goal.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.goal.clear": /* @__PURE__ */ Object.freeze({
      method: "session.goal.clear",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.goal.control": /* @__PURE__ */ Object.freeze({
      method: "session.goal.control",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
