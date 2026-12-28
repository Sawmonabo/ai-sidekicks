// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The workflows screens share `workflow.subscribe` for the hold on new runs and changes to runs, steps, webhooks, schedules and definitions.

import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { SessionId } from "../session/id.js";
import type { WorkflowDefinitionId, WorkflowNodeId } from "./definition/document.js";
import type { WorkflowDefinitionSummary } from "./definition/methods.js";
import type { WorkflowRunId } from "./run/id.js";
import type { WorkflowRunSummary } from "./run/list.js";
import type { WorkflowStep } from "./run/step/record.js";

/**
 * What happened to a schedule. `armed` and `disarmed` are its state, which a later frame replaces;
 * `fired` and `skipped` (a fire the overlap policy skipped, never a run) are events never folded.
 */
export type WorkflowScheduleChange = "armed" | "disarmed" | "fired" | "skipped";
/**
 * One `workflow.subscribe` frame: the hold first, then state frames (`newRunHold`, `run`, `step`,
 * `definition`, `webhookChanged`, a schedule `armed` or `disarmed`), each its key's newest value.
 * A removal and a schedule `fired` or `skipped` are events, each sent and never folded into a
 * later one. There is no cursor and no dropped mark.
 */
export type WorkflowSubscribeNotification =
  | {
      kind: "newRunHold";
      /**
       * Whether the hold is on.
       */
      held: boolean;
      /**
       * How many starts wait behind it.
       */
      waitingStartCount: number;
    }
  | {
      kind: "run";
      /**
       * The run.
       */
      run: WorkflowRunSummary;
    }
  | {
      kind: "runsRemoved";
      /**
       * The runs.
       *
       * @minItems 1
       */
      workflowRunIds: [WorkflowRunId, ...WorkflowRunId[]];
    }
  | {
      kind: "step";
      /**
       * The step's run.
       */
      workflowRunId: WorkflowRunId;
      /**
       * The step.
       */
      step: WorkflowStep;
    }
  | {
      kind: "schedule";
      /**
       * The workflow.
       */
      definitionId: WorkflowDefinitionId;
      /**
       * The schedule's trigger node.
       */
      nodeId: WorkflowNodeId;
      /**
       * What happened.
       */
      event: WorkflowScheduleChange;
      /**
       * The occurrence it happened for.
       */
      scheduledAt: WireInstant;
      /**
       * The next fire, while the schedule stays armed.
       */
      nextFireAt?: WireInstant;
    }
  | {
      kind: "webhookChanged";
      /**
       * Present for that workflow's activity, absent for a change of the shared listener.
       */
      definitionId?: WorkflowDefinitionId;
    }
  | {
      kind: "definition";
      /**
       * The workflow.
       */
      definition: WorkflowDefinitionSummary;
    }
  | {
      kind: "definitionRemoved";
      /**
       * The workflow.
       */
      definitionId: WorkflowDefinitionId;
    };

/**
 * The `workflow.subscribe` input: one subscription for the whole runs list and the canvas
 * overlay, never one per row. Without `sessionId` it covers every run this daemon ran.
 */
export interface WorkflowSubscribeRequest {
  /**
   * Follow only this session's runs and the shared scheduler hold. Omit for machine-wide
   * workflow changes, including definitions, webhooks and schedules.
   */
  sessionId?: SessionId;
  /**
   * The workflow whose runs and schedule it follows; absent for every workflow.
   */
  definitionId?: WorkflowDefinitionId;
}

/** The methods of {@link WORKFLOW_SUBSCRIPTION_METHOD_DESCRIPTORS}, each with its kind. */
export interface WorkflowSubscriptionMethodDescriptors {
  readonly "workflow.subscribe": {
    readonly method: "workflow.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link WORKFLOW_SUBSCRIPTION_METHOD_DESCRIPTORS}. */
export interface WorkflowSubscriptionMethodTypes {
  readonly "workflow.subscribe": {
    readonly params: WorkflowSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: WorkflowSubscribeNotification;
  };
}
/** The `workflow.subscribe` method's table. */
export const WORKFLOW_SUBSCRIPTION_METHOD_DESCRIPTORS: WorkflowSubscriptionMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "workflow.subscribe": /* @__PURE__ */ Object.freeze({
      method: "workflow.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
