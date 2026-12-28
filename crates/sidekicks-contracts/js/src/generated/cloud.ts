// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A session's work in its provider's own cloud: a task with attempts, or a cloud session.

import type { NonBlankText } from "./internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "./jsonrpc/streaming.js";
import type { ProviderAccountId } from "./provider/account/record.js";
import type { ProviderId } from "./provider/id.js";
import type { SessionId } from "./session/id.js";
import type { SessionTargetRequest } from "./session/methods.js";
import type { SnapshotId } from "./session/restore.js";

/** The longest cloud task id the daemon accepts. */
export const CLOUD_TASK_ID_MAX_LEN = 256 as const;

/** The longest cloud environment label the daemon accepts. */
export const CLOUD_ENVIRONMENT_LABEL_MAX_LEN = 256 as const;

/** The most attempts one cloud task runs: its provider's own bound. */
export const CLOUD_TASK_ATTEMPTS_MAX = 4 as const;

/** Every reason an account is not entitled to the cloud, for the session menu that shows why. */
export const CLOUD_ACCOUNT_NOT_ENTITLED_REASONS = ["signInKindNotEntitled"] as const;

/**
 * The id the provider gave its cloud work: a task's id, or a cloud session's id.
 */
export type CloudTaskId = string & { readonly __brand: "CloudTaskId" };
/**
 * Why the account is not entitled to the provider's cloud: it is signed in a way that lacks it.
 */
export type CloudAccountNotEntitledReason = "signInKindNotEntitled";
/**
 * What the provider reported when a task's attempt was applied to the session's folder: all of
 * it, part of it with the paths it skipped and the paths in conflict, or an error in the
 * provider's own words.
 */
export type CloudBringBack =
  | {
      outcome: "applied";
      /**
       * The file checkpoint immediately before this attempt was applied.
       */
      snapshotId: SnapshotId;
    }
  | {
      outcome: "partial";
      /**
       * The file checkpoint immediately before this attempt was applied.
       */
      snapshotId: SnapshotId;
      /**
       * The paths it skipped.
       */
      skippedPaths: string[];
      /**
       * The paths in conflict.
       */
      conflictingPaths: string[];
    }
  | {
      outcome: "error";
      /**
       * The provider's message.
       */
      message: string;
    };
/**
 * A state of a cloud task its provider reported without an error.
 */
export type CloudTaskState = "pending" | "ready" | "applied";
/**
 * One piece of a session's cloud work, with only the state its provider reported.
 */
export type CloudWork =
  | {
      /**
       * Always `task`.
       */
      kind: "task";
      /**
       * The task.
       */
      taskId: CloudTaskId;
      /**
       * The session that sent it.
       */
      sessionId: SessionId;
      /**
       * The provider whose cloud runs it.
       */
      provider: ProviderId;
      /**
       * Its address on the provider's site, as the start printed it.
       */
      url: string;
      /**
       * The environment it runs in.
       */
      environment: string;
      /**
       * The selected native environment when the list supplied its id.
       */
      environmentId?: string;
      /**
       * How many attempts it runs.
       */
      attempts: number;
      /**
       * The last bring-back of this task, or `null` before the first.
       */
      bringBack: CloudBringBack | null;
      /**
       * Its state.
       */
      state: CloudTaskState;
    }
  | {
      /**
       * Always `task`.
       */
      kind: "task";
      /**
       * The task.
       */
      taskId: CloudTaskId;
      /**
       * The session that sent it.
       */
      sessionId: SessionId;
      /**
       * The provider whose cloud runs it.
       */
      provider: ProviderId;
      /**
       * Its address on the provider's site, as the start printed it.
       */
      url: string;
      /**
       * The environment it runs in.
       */
      environment: string;
      /**
       * The selected native environment when the list supplied its id.
       */
      environmentId?: string;
      /**
       * How many attempts it runs.
       */
      attempts: number;
      /**
       * The last bring-back of this task, or `null` before the first.
       */
      bringBack: CloudBringBack | null;
      /**
       * Always `error`.
       */
      state: "error";
      /**
       * The provider's own message, or `null` where the provider's route returns none; the
       * task's page at `url` shows it.
       */
      errorMessage: string | null;
    }
  | {
      /**
       * Always `session`.
       */
      kind: "session";
      /**
       * The name the provider gave the conversation, also used when importing it.
       */
      title: string;
      /**
       * The cloud session.
       */
      taskId: CloudTaskId;
      /**
       * The session that sent it.
       */
      sessionId: SessionId;
      /**
       * The provider whose cloud holds it.
       */
      provider: ProviderId;
      /**
       * Always `submitted`.
       */
      state: "submitted";
      /**
       * Its address on the provider's site.
       */
      url: string;
    };
/**
 * A cloud prompt belongs to its submitting session. Forks keep the prompt
 * and its origin without the task id, account or permission to act on it.
 */
export type CloudTaskLink =
  | {
      /**
       * The work.
       */
      taskId: CloudTaskId;
      /**
       * The account it runs under.
       */
      providerAccountId: ProviderAccountId;
      /**
       * What to follow until the task first appears. Sessions need no poll.
       */
      submission?: CloudTaskSubmission;
    }
  | {
      /**
       * The agent never received this prompt as a local message.
       */
      inheritedFromParent: true;
    };
/**
 * Which controls the composer shows for this provider's cloud.
 */
export type CloudWorkKind = "task" | "session";
/**
 * Whether the session can send to its provider's cloud, read from stored data with no process:
 * absent, unavailable for one of two reasons, or available.
 */
export type CloudTaskAvailability =
  | {
      state: "absent";
    }
  | {
      state: "accountNotEntitled";
      /**
       * Why.
       */
      reason: CloudAccountNotEntitledReason;
      /**
       * The session's provider, whose own sentence the row draws.
       */
      provider: ProviderId;
      /**
       * The driver's explanation of which sign-in to use.
       */
      message: string;
    }
  | {
      state: "githubRemoteRequired";
    }
  | {
      state: "available";
      /**
       * The selection to keep until the person cancels or sends.
       */
      target: CloudDestination;
    };
/**
 * What bringing cloud work back did: for a task, what the apply reported; for a cloud session,
 * the new session the returned work opened as.
 */
export type CloudTaskApplyResponse =
  | {
      kind: "task";
      /**
       * What the apply reported.
       */
      bringBack: CloudBringBack;
    }
  | {
      kind: "session";
      /**
       * The new session.
       */
      sessionId: SessionId;
    };

/**
 * The `cloud.accountNotEntitled` refusal's details: why, and the session's provider, so the
 * screen draws that provider's own sentence and remedy.
 */
export interface CloudAccountNotEntitledDetails {
  /**
   * Why.
   */
  reason: CloudAccountNotEntitledReason;
  /**
   * The session's provider.
   */
  provider: ProviderId;
}
/**
 * The destination offered when the person armed their next message.
 */
export interface CloudDestination {
  /**
   * Which cloud operation the person chose.
   */
  kind: CloudWorkKind;
  /**
   * The session's provider.
   */
  provider: ProviderId;
  /**
   * The account whose environments and cloud work the composer can use.
   */
  providerAccountId: ProviderAccountId;
}
/**
 * A typed label or an environment from this account's task list.
 */
export interface CloudEnvironment {
  /**
   * The name the person sees.
   */
  label: string;
  /**
   * When present the command uses this id even if another environment has the same name.
   */
  id?: string;
}
/**
 * `cloud.task.start` sends one message to the session's provider's cloud.
 */
export interface CloudTaskStartRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The selected session binding and operation.
   */
  target: CloudDestination;
  /**
   * Retries of the same send keep this key.
   */
  clientIdempotencyKey: string;
  /**
   * The message.
   */
  prompt: NonBlankText;
  /**
   * The chosen environment.
   */
  environment?: CloudEnvironment;
  /**
   * How many attempts to run.
   */
  attempts?: number;
}
/**
 * The new work's id.
 */
export interface CloudTaskStartResponse {
  /**
   * The new work.
   */
  taskId: CloudTaskId;
}
/**
 * A submitted task's launch details, so polling can resume even before its first report.
 */
export interface CloudTaskSubmission {
  /**
   * The provider the task was started on.
   */
  provider: ProviderId;
  /**
   * Its address as printed by the provider.
   */
  url: string;
  /**
   * The environment the task runs in.
   */
  environment: string;
  /**
   * The exact environment selected in the provider's list, absent for a typed label.
   */
  environmentId?: string;
  /**
   * How many attempts were requested.
   */
  attempts: number;
}
/**
 * Read only the environments of the selected account.
 */
export interface CloudEnvironmentListRequest {
  /**
   * The session that armed this message.
   */
  sessionId: SessionId;
  /**
   * The selected account and operation.
   */
  target: CloudDestination;
}
/**
 * The environment labels the composer offers.
 */
export interface CloudEnvironmentListResponse {
  /**
   * The last choice for this project and account, or `null` before its first.
   */
  projectEnvironment: CloudEnvironment | null;
  /**
   * The environments this account's tasks already name.
   */
  environments: CloudEnvironment[];
}
/**
 * A stored report with the actions the submitting installation can perform now.
 */
export interface CloudTaskView {
  /**
   * History survives changes to the installed provider.
   */
  task: CloudWork;
  /**
   * Compare at the start of a bring-back, including after a release or Undo.
   */
  revision: string;
  /**
   * The provider can read the selected attempt.
   */
  canReadDiff: boolean;
  /**
   * The provider can bring this work back and no previous claim blocks it.
   */
  canBringBack: boolean;
}
/**
 * The session's whole set of cloud work, sent first on subscribing and again on each change, so a
 * subscriber never composes changes into a set of its own.
 */
export interface CloudTaskSubscribeFrame {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Its cloud work.
   */
  tasks: CloudTaskView[];
}
/**
 * `cloud.task.read`: the cloud work to read.
 */
export interface CloudTaskReadRequest {
  /**
   * The work.
   */
  taskId: CloudTaskId;
}
/**
 * `cloud.task.diff.read` and `cloud.task.apply`: one task's attempt, `attempt` picking one of a
 * task's several; for `cloud.task.apply` on a cloud session, the session to pull back.
 */
export interface CloudTaskAttemptRequest {
  /**
   * The work.
   */
  taskId: CloudTaskId;
  /**
   * The attempt.
   */
  attempt?: number;
}
/**
 * Bring back the exact report the person chose.
 */
export interface CloudTaskApplyRequest {
  /**
   * The selected task and attempt.
   */
  target: CloudTaskAttemptRequest;
  /**
   * The observed task revision.
   */
  revision: string;
}
/**
 * The attempt's diff as the provider prints it, for the review pane to show read-only.
 */
export interface CloudTaskDiffReadResponse {
  /**
   * The task.
   */
  taskId: CloudTaskId;
  /**
   * The attempt.
   */
  attempt: number;
  /**
   * Its diff.
   */
  diff: string;
}
/**
 * Exclusive claim on one ready attempt before any file is published.
 */
export interface CloudTaskCheckpointedPayload {
  /**
   * The exact report reviewed before preparing the patch.
   */
  task: {
    /**
     * Always `task`.
     */
    kind: "task";
    /**
     * The task.
     */
    taskId: CloudTaskId;
    /**
     * The session that sent it.
     */
    sessionId: SessionId;
    /**
     * The provider whose cloud runs it.
     */
    provider: ProviderId;
    /**
     * Its address on the provider's site, as the start printed it.
     */
    url: string;
    /**
     * The environment it runs in.
     */
    environment: string;
    /**
     * The selected native environment when the list supplied its id.
     */
    environmentId?: string;
    /**
     * How many attempts it runs.
     */
    attempts: number;
    /**
     * The last bring-back of this task, or `null` before the first.
     */
    bringBack: CloudBringBack | null;
    /**
     * Its state.
     */
    state: CloudTaskState;
  };
  /**
   * The first task read's revision, which an intervening Undo cannot restore.
   */
  revision: string;
  /**
   * Which attempt produced the patch.
   */
  attempt: number;
  /**
   * The checkpoint that can undo this application.
   */
  snapshotId: SnapshotId;
  /**
   * Checkout-relative paths in checkpoint version order.
   */
  plannedPaths: string[];
  /**
   * Paths the merge could not prepare.
   */
  skippedPaths: string[];
  /**
   * Prepared paths containing conflicts.
   */
  conflictingPaths: string[];
}
/**
 * The `cloud.task.updated` payload: cloud work was sent, its provider reported a new state, or it
 * was brought back. It carries the whole work as it now stands, so the session's record of its
 * cloud work is the latest of these per id.
 */
export interface CloudTaskUpdatedPayload {
  /**
   * The work.
   */
  task: CloudWork;
  /**
   * The new local conversation, committed atomically with this successful pull.
   */
  importedSessionId?: SessionId;
  /**
   * The claim released after verifying that no file changed.
   */
  releasedSnapshotId?: SnapshotId;
  /**
   * The number of saved versions Undo must account for on an applied or partial result.
   */
  retainedFileCount?: number;
}

export {
  validateCloudBringBack,
  validateCloudTaskCheckpointedPayload,
  validateCloudTaskId,
  validateCloudTaskLink,
  validateCloudTaskState,
  validateCloudTaskSubmission,
  validateCloudTaskUpdatedPayload,
  validateCloudWork,
} from "./checks/cloud.js";

/** The methods of {@link CLOUD_METHOD_DESCRIPTORS}, each with its kind. */
export interface CloudMethodDescriptors {
  readonly "cloud.task.start": {
    readonly method: "cloud.task.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "cloud.task.availability.read": {
    readonly method: "cloud.task.availability.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "cloud.environment.list": {
    readonly method: "cloud.environment.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "cloud.task.subscribe": {
    readonly method: "cloud.task.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "cloud.task.read": {
    readonly method: "cloud.task.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "cloud.task.diff.read": {
    readonly method: "cloud.task.diff.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "cloud.task.apply": {
    readonly method: "cloud.task.apply";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link CLOUD_METHOD_DESCRIPTORS}. */
export interface CloudMethodTypes {
  readonly "cloud.task.start": {
    readonly params: CloudTaskStartRequest;
    readonly result: CloudTaskStartResponse;
  };
  readonly "cloud.task.availability.read": {
    readonly params: SessionTargetRequest;
    readonly result: CloudTaskAvailability;
  };
  readonly "cloud.environment.list": {
    readonly params: CloudEnvironmentListRequest;
    readonly result: CloudEnvironmentListResponse;
  };
  readonly "cloud.task.subscribe": {
    readonly params: SessionTargetRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: CloudTaskSubscribeFrame;
  };
  readonly "cloud.task.read": { readonly params: CloudTaskReadRequest; readonly result: CloudWork };
  readonly "cloud.task.diff.read": {
    readonly params: CloudTaskAttemptRequest;
    readonly result: CloudTaskDiffReadResponse;
  };
  readonly "cloud.task.apply": {
    readonly params: CloudTaskApplyRequest;
    readonly result: CloudTaskApplyResponse;
  };
}
/** The `cloud.*` methods. */
export const CLOUD_METHOD_DESCRIPTORS: CloudMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "cloud.task.start": /* @__PURE__ */ Object.freeze({
    method: "cloud.task.start",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "cloud.task.availability.read": /* @__PURE__ */ Object.freeze({
    method: "cloud.task.availability.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "cloud.environment.list": /* @__PURE__ */ Object.freeze({
    method: "cloud.environment.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "cloud.task.subscribe": /* @__PURE__ */ Object.freeze({
    method: "cloud.task.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "cloud.task.read": /* @__PURE__ */ Object.freeze({
    method: "cloud.task.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "cloud.task.diff.read": /* @__PURE__ */ Object.freeze({
    method: "cloud.task.diff.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "cloud.task.apply": /* @__PURE__ */ Object.freeze({
    method: "cloud.task.apply",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});
