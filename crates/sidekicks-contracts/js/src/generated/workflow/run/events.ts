// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The events a workflow run appends about the run as a whole: it started, joined a chain, was gated, waited, began winding down on a cancel or a failure, failed, parked on a step the daemon's stop cut, completed, was canceled, resumed, kept or deleted, and its results were posted into a session.

import type { ProviderId } from "../../provider/id.js";
import type { RepoMountId } from "../../repo/mount.js";
import type { SessionId } from "../../session/id.js";
import type {
  WorkflowContentHash,
  WorkflowDefinitionId,
  WorkflowNodeId,
  WorkflowVersionId,
} from "../definition/document.js";
import type {
  WorkflowBinaryRef,
  WorkflowPinnedItem,
  WorkflowStepError,
} from "../definition/item.js";
import type { WorkflowCancelReason, WorkflowNodeExecuteScope } from "./control.js";
import type { WorkflowRunId } from "./id.js";
import type { WorkflowRunEpoch } from "./snapshot.js";
import type { WorkflowRunStatus } from "./status.js";
import type { WorkflowReadiedStep, WorkflowReusedStep } from "./step/events.js";
import type { WorkflowPayloadRef, WorkflowStepKey } from "./step/record.js";
import type {
  WorkflowRunChainPlace,
  WorkflowRunMode,
  WorkflowRunTrigger,
  WorkflowStartedBy,
} from "./trigger.js";

/**
 * Whether a failed run is parked, waiting for a person to resume it, or ended.
 */
export type WorkflowRunFailedOutcome = "parked" | "ended";

/**
 * The node a node run targets and what it covers, as its started event and its row name it.
 */
export interface WorkflowNodeRun {
  /**
   * The target node.
   */
  nodeId: WorkflowNodeId;
  /**
   * What the node run covers.
   */
  scope: WorkflowNodeExecuteScope;
}
/**
 * One earlier step a node run or a retry replays in place of running its node, as its start
 * stored it in the run's session: the node, the step whose data it carries, its input and output,
 * its output's item counts and, where that step recorded one, the hash of its pin.
 */
export interface WorkflowStartedReusedStep {
  /**
   * The node the step replays.
   */
  nodeId: WorkflowNodeId;
  /**
   * The earlier step whose data it carries.
   */
  reusedFrom: WorkflowReusedStep;
  /**
   * The earlier step's input.
   */
  inputRef: WorkflowPayloadRef;
  /**
   * The earlier step's output.
   */
  outputRef: WorkflowPayloadRef;
  /**
   * Assignments to replay in this run without writing the workflow's kept values again.
   */
  runVariablesRef?: WorkflowPayloadRef;
  /**
   * How many items each main output holds, in output order.
   */
  outputItemCounts: number[];
  /**
   * The hash of the pin the earlier step gave, where it gave one.
   */
  pinHash?: WorkflowContentHash;
}
/**
 * `workflow.run.started`: how the run was started and by whom, the trigger node that started
 * it, its place in its chain, the node a node run targets, the run a retry retries, the pins
 * it honors, inline or past the inline cap as a stored payload, the earlier steps it replays
 * and the input its trigger step starts on, so the run row and its walk rebuild from events.
 * `inputRef` is absent exactly on a node run or a retry that reuses its trigger's step, which
 * writes no trigger row, `retriedWorkflowRunId` is present exactly on a retry, and `pinData`
 * and `pinDataRef` are never both present.
 */
export interface WorkflowRunStartedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * How it was started.
   */
  mode: WorkflowRunMode;
  /**
   * Who or what started it.
   */
  startedBy: WorkflowStartedBy;
  /**
   * The exact execution that asked for this child run.
   */
  parentStep?: WorkflowStepKey;
  /**
   * The run whose private folder this run works in, absent for chat and repo folders.
   */
  folderRunId?: WorkflowRunId;
  /**
   * The managed chat folder this run keeps if its session converts to a project.
   */
  chatMountId?: RepoMountId;
  /**
   * The trigger node that started it.
   */
  trigger: WorkflowRunTrigger;
  /**
   * Its place in its chain.
   */
  chain: WorkflowRunChainPlace;
  /**
   * The provider the run's command steps use; absent when the workflow names none.
   */
  provider?: ProviderId;
  /**
   * The resolved background-browser setting, retained for the lifetime of the run.
   */
  sandboxBackgroundBrowser: boolean;
  /**
   * The node a node run targets; absent on a whole run.
   */
  nodeRun?: WorkflowNodeRun;
  /**
   * The run a retry retries; present exactly on a retry.
   */
  retriedWorkflowRunId?: WorkflowRunId;
  /**
   * How the first run in this retry chain started. A missing origin never grants a
   * retry permission to post results into a conversation.
   */
  retriedMode?: WorkflowRunMode;
  /**
   * The test data pinned onto its nodes by node id as the run started, which it gives in
   * place of running them for its whole life; absent where it honors no pin.
   */
  pinData?: {
    [k: string]: WorkflowPinnedItem[] | undefined;
  };
  /**
   * The pins `pinData` would hold, stored as one payload where their JSON passes the
   * inline cap: an artifact holding that record, its item count the nodes it pins; absent
   * where `pinData` holds them or the run honors no pin.
   */
  pinDataRef?: WorkflowPayloadRef;
  /**
   * The earlier steps a node run or a retry replays in place of running their nodes, each
   * node's in its earlier run's execution order; absent on a run that replays none.
   */
  reusedSteps?: WorkflowStartedReusedStep[];
  /**
   * The input its trigger step starts on; absent on a node run or a retry that reuses its
   * trigger's step.
   */
  inputRef?: WorkflowPayloadRef;
}
/**
 * `workflow.run.canceling`: a person's cancel of the run was taken and its steps wind down,
 * written in the write that takes it, before any step has settled, so a restart finishes the
 * cancel; `reason` and `error` are the ones its `workflow.run.canceled` repeats.
 */
export interface WorkflowRunCancelingPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * The person's reason.
   */
  reason?: WorkflowCancelReason;
  /**
   * The run's error, where the cancel stores one.
   */
  error?: WorkflowStepError;
}
/**
 * `workflow.run.canceled`, written with the status in one step, so rebuilding the run from the
 * log cannot bring a canceled run back. `reason` is the person's, when one was given; a
 * chain's `Stop them all` cancels with none. `error` is the run's error the cancel stored,
 * carrying the reason as its message.
 */
export interface WorkflowRunCanceledPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * The person's reason.
   */
  reason?: WorkflowCancelReason;
  /**
   * The run's error, where the cancel stored one.
   */
  error?: WorkflowStepError;
}
/**
 * `workflow.run.crashed`: the daemon stopped while the run went on, and its next start's sweep
 * found nothing of it left to run, or a version or log that no longer reads: a run whose
 * version holds a kind this daemon lacks, or a state the restart cannot decide. Written with
 * the status in one step, so a rebuild ends it too. `error` says why, where the sweep knows.
 */
export interface WorkflowRunCrashedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * Why the sweep ended it, where it knows.
   */
  error?: WorkflowStepError;
}
/**
 * `workflow.run.deleted`, written with the delete of the run's rows in one step, so rebuilding
 * the runs from the log leaves out a run the person deleted, whose earlier events the log
 * keeps.
 */
export interface WorkflowRunDeletedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
}
/**
 * `workflow.run.keepChanged`, written with the run's Keep mark in one step, so rebuilding the
 * runs from the log keeps the mark the person left.
 */
export interface WorkflowRunKeepChangedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * Whether the run is kept now.
   */
  kept: boolean;
}
/**
 * `workflow.chain.runJoined`: a run joined the chain whose first run is `chainRootRunId` and was
 * counted on that first run's row. It is appended in the first run's session, in the joining
 * run's start write, so rebuilding that session's runs counts every run the chain started.
 */
export interface WorkflowChainRunJoinedPayload {
  /**
   * The session of the chain's first run, whose log keeps the count.
   */
  sessionId: SessionId;
  /**
   * The chain's first run.
   */
  chainRootRunId: WorkflowRunId;
  /**
   * The run that joined.
   */
  workflowRunId: WorkflowRunId;
}
/**
 * `workflow.gate.reached`: the run reached a gate that must be answered before it goes on.
 */
export interface WorkflowGateReachedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
}
/**
 * The step whose failure ended a run, by its node, its attempt and which execution of the
 * node; the run is the event's own.
 */
export interface WorkflowRunEndingStep {
  /**
   * The node.
   */
  nodeId: WorkflowNodeId;
  /**
   * Which attempt at the step, counted from 1: each retry is a new attempt.
   */
  attempt: number;
  /**
   * Which execution of the node, increasing through the run.
   */
  executionIndex: number;
}
/**
 * `workflow.run.failing`: a failure decided the run's end, a step's failure routed to its end
 * or the run cap, and its other steps wind down; written in the write that decides it, so a
 * restart ends the run on the same step and error, which its `workflow.run.failed` repeats.
 */
export interface WorkflowRunFailingPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * The step the run's ending sits on.
   */
  endingStep: WorkflowRunEndingStep;
  /**
   * The run's error.
   */
  error: WorkflowStepError;
}
/**
 * `workflow.run.failed`: the run failed on a step and either parked or ended. A parked run
 * leaves the cause to that step's own event; an ended run names the step its ending sits on
 * and the run's error, which a run cap makes the cap's own.
 */
export interface WorkflowRunFailedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * Whether the run parked or ended.
   */
  outcome: WorkflowRunFailedOutcome;
  /**
   * The step the run's ending sits on; present exactly when the run ended.
   */
  endingStep?: WorkflowRunEndingStep;
  /**
   * The run's error; present exactly when the run ended.
   */
  error?: WorkflowStepError;
}
/**
 * `workflow.run.stopped`: the run parked on a step the daemon's stop cut, with no failed step
 * beside it; it holds with no end instant until it is resumed, canceled or deleted, and the
 * stopped step's own `workflow.step.stopped` names it.
 */
export interface WorkflowRunStoppedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
}
/**
 * `workflow.run.completed`: the run reached its last steps and succeeded.
 */
export interface WorkflowRunCompletedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
}
/**
 * `workflow.run.waiting`: the run started waiting, on a person, on its chain's question or on
 * a spent provider account; the waiting step's own `workflow.phase.suspended` says which.
 */
export interface WorkflowRunWaitingPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
}
/**
 * One step a resumed run picks up, by its node, its attempt and which execution of the node;
 * the run is the event's own.
 */
export interface WorkflowResumedStep {
  /**
   * The node.
   */
  nodeId: WorkflowNodeId;
  /**
   * Which attempt at the step, counted from 1: each retry is a new attempt.
   */
  attempt: number;
  /**
   * Which execution of the node, increasing through the run.
   */
  executionIndex: number;
}
/**
 * Where a resumed run picks up, so a reader rebuilds it without replaying the run's whole history:
 * the steps going on and the approval steps still waiting for an answer.
 */
export interface WorkflowResumptionPoint {
  /**
   * The steps going on.
   */
  activeSteps: WorkflowResumedStep[];
  /**
   * The approval steps still waiting for an answer.
   */
  pendingGates: WorkflowNodeId[];
}
/**
 * `workflow.run.resumed`: a person or an armed schedule resumed a waiting or failed run, with
 * where it picks up and, only on an accepted re-pin, the version it left and the one it
 * joined, both or neither, with the steps the joined version keeps.
 */
export interface WorkflowRunResumedPayload {
  /**
   * The session the run lives in.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * The definition it came from.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * The version it pins.
   */
  workflowVersionId: WorkflowVersionId;
  /**
   * The run's execution from this resume on: the next one where the resume runs steps
   * again, the one under way otherwise.
   */
  epoch: WorkflowRunEpoch;
  /**
   * Where it picks up.
   */
  resumptionPoint: WorkflowResumptionPoint;
  /**
   * The version the run left, on an accepted re-pin.
   */
  repinnedFromWorkflowVersionId?: WorkflowVersionId;
  /**
   * The version the run joined, on an accepted re-pin.
   */
  repinnedToWorkflowVersionId?: WorkflowVersionId;
  /**
   * On an accepted re-pin, the run's settled steps the joined version keeps, whose outputs
   * its walk replays, in execution order; absent otherwise.
   */
  keptSteps?: WorkflowResumedStep[];
  /**
   * The steps this event's write readied, each with what its `pending` row stores; empty
   * where it readied none.
   */
  readied: WorkflowReadiedStep[];
}
/**
 * `workflow.results.posted`: a finished run's results landed as the results row in `sessionId`,
 * the session that asked. It follows the run's final status.
 */
export interface WorkflowResultsPostedPayload {
  /**
   * The session that asked.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  workflowRunId: WorkflowRunId;
  /**
   * Name from the version the run used, kept even if the run is deleted.
   */
  name: string;
  /**
   * The outcome at the end of the run.
   */
  status: WorkflowRunStatus;
  /**
   * Elapsed time from start to finish in milliseconds.
   */
  durationMs: number;
  /**
   * Whether this completes a run in the conversation that asked for it.
   */
  automatic: boolean;
  /**
   * A copied result carries its files without a local workflow run to open.
   */
  historical?: true;
  /**
   * Files saved by the run for the person, in creation order.
   */
  files: WorkflowBinaryRef[];
  /**
   * The run's summary, falling back to the cause of a failure.
   */
  summary?: string;
}

export {
  validateWorkflowChainRunJoinedPayload,
  validateWorkflowGateReachedPayload,
  validateWorkflowNodeRun,
  validateWorkflowResultsPostedPayload,
  validateWorkflowResumedStep,
  validateWorkflowResumptionPoint,
  validateWorkflowRunCanceledPayload,
  validateWorkflowRunCancelingPayload,
  validateWorkflowRunCompletedPayload,
  validateWorkflowRunCrashedPayload,
  validateWorkflowRunDeletedPayload,
  validateWorkflowRunEndingStep,
  validateWorkflowRunFailedOutcome,
  validateWorkflowRunFailedPayload,
  validateWorkflowRunFailingPayload,
  validateWorkflowRunKeepChangedPayload,
  validateWorkflowRunResumedPayload,
  validateWorkflowRunStartedPayload,
  validateWorkflowRunStoppedPayload,
  validateWorkflowRunWaitingPayload,
  validateWorkflowStartedReusedStep,
} from "../../checks/workflow/run/events.js";
