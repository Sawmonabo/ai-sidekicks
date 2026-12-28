// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Work that holds an update, and the service's admission closing at idle.

import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { SessionId } from "../session/id.js";
import type { WorkflowRunId } from "../workflow/run/id.js";

/**
 * A destination where a person can finish the work.
 */
export type DaemonWorkTitle =
  | {
      kind: "session";
      /**
       * The session to open.
       */
      sessionId: SessionId;
      /**
       * Its current name.
       */
      title: string;
    }
  | {
      kind: "workflow";
      /**
       * The run to open.
       */
      workflowRunId: WorkflowRunId;
      /**
       * Its workflow's name.
       */
      title: string;
    };
/**
 * The desktop saves windows between two observations of the same service.
 */
export type DaemonIdleRestartMode = "prepare" | "ifIdle";
/**
 * Work and the outcome of the requested idle check.
 */
export type DaemonIdleRestartNotification =
  | {
      kind: "waiting";
      /**
       * Work the service cannot carry through a restart.
       */
      waitingOn: DaemonWorkInFlight;
    }
  | {
      kind: "ready";
    }
  | {
      kind: "closed";
    };

/**
 * Running work that holds an update. Queued work and idle prompts survive a restart.
 */
export interface DaemonWorkInFlight {
  /**
   * Running sessions and workflow runs, in display order.
   *
   * @maxItems 3
   */
  titles:
    | []
    | [DaemonWorkTitle]
    | [DaemonWorkTitle, DaemonWorkTitle]
    | [DaemonWorkTitle, DaemonWorkTitle, DaemonWorkTitle];
  /**
   * Further sessions and workflow runs.
   */
  moreCount: number;
  /**
   * Working conversations a person typed in a provider's shared terminal service.
   */
  terminalProviderSessionCount: number;
  /**
   * Shells in use, including those with input or an unknown prompt.
   */
  terminalCount: number;
}
/**
 * An omitted mode waits and closes in one operation, for callers without windows to save.
 */
export interface DaemonIdleRestartRequest {
  /**
   * Which part of the desktop handoff to perform.
   */
  mode?: DaemonIdleRestartMode;
}

/** The methods of {@link DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS}, each with its kind. */
export interface DaemonIdleRestartMethodDescriptors {
  readonly "daemon.idleRestart.subscribe": {
    readonly method: "daemon.idleRestart.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS}. */
export interface DaemonIdleRestartMethodTypes {
  readonly "daemon.idleRestart.subscribe": {
    readonly params: DaemonIdleRestartRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: DaemonIdleRestartNotification;
  };
}
/** The update's cancellable request to end the service on reaching idle. */
export const DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS: DaemonIdleRestartMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "daemon.idleRestart.subscribe": /* @__PURE__ */ Object.freeze({
      method: "daemon.idleRestart.subscribe",
      procedureType: "subscription",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
