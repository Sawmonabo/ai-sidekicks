// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Run control: pause and resume, the recovery question after a restart, the run state stream and the run-control method table, which also serves the queue, interventions, a child's own controls and the provider's choices a run waits on.

import type { SourcePosition } from "../event/envelope.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { InterruptReason } from "../orchestration.js";
import type { ExecutionPosture } from "../provider/driver/capabilities.js";
import type { RecoveryCondition } from "../provider/driver/recovery.js";
import type { ProviderId } from "../provider/id.js";
import type { ToolCallId } from "../provider/tool-call.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { RunSafetyBufferingUpdatedPayload } from "../session/controls/events.js";
import type { EventCursor, SessionId } from "../session/id.js";
import type { SessionMessageState } from "../session/messaging.js";
import type {
  SessionRestoreOutcome,
  SessionRestorePreviewResponse,
  SessionRestoreStops,
  SessionRestoreTarget,
} from "../session/restore.js";
import type {
  AgentChildRunInterruptRequest,
  AgentChildRunInterruptResponse,
  AgentChildRunPausedUpdateRequest,
  AgentChildRunPausedUpdateResponse,
  AgentChildRunSteerRequest,
  AgentChildRunStopAllRequest,
  AgentChildRunStopAllResponse,
} from "./children.js";
import type { RunFailureCause } from "./failure-cause.js";
import type { RunId } from "./id.js";
import type { AgentRunInterveneRequest, AgentRunInterveneResponse } from "./intervention.js";
import type {
  AgentRunRefusalChoiceResolveRequest,
  AgentRunUsageCreditsChoiceResolveRequest,
} from "./provider-choice.js";
import type {
  AgentQueueItemCancelRequest,
  AgentQueueItemCancelResponse,
  AgentQueueItemCreateRequest,
  AgentQueueItemCreateResponse,
  AgentQueueItemListRequest,
  AgentQueueItemListResponse,
  AgentQueueItemReorderRequest,
  AgentQueueItemSubscribeRequest,
  QueueItemId,
  RunQueueStreamFrame,
} from "./queue.js";
import type { RunState } from "./state.js";
import type { SubagentId } from "./subagent.js";

/** The control's run is gone. */
export const AGENT_RUN_NOT_FOUND_CODE = "agent.run.notFound" as const;

/** A move the run's current state disallows, such as answering a settled choice. */
export const AGENT_RUN_INVALID_TRANSITION_CODE = "agent.run.invalidTransition" as const;

/** A pause or resume with a mismatched run version leaves the run unchanged. */
export const AGENT_RUN_VERSION_STALE_CODE = "agent.run.versionStale" as const;

/**
 * Why a run failed.
 */
export type RunFailureCategory =
  | "providerFailure"
  | "transportFailure"
  | "localPersistenceFailure"
  | "projectionFailure"
  | "refused"
  | "setupFailure";
/**
 * How a process ended under work it carried: exactly one of its exit code, the signal that ended
 * it and the silence the daemon ended a provider service for, and the last lines it printed.
 * `agent.run.failed` carries a provider process's under the turn; a process the daemon closed
 * itself for any other reason, or a sleep, records none.
 */
export type ProcessExit =
  | {
      /**
       * The exit code.
       */
      exitCode: number;
      /**
       * Never present beside an exit code.
       */
      signal?: never;
      /**
       * Never present beside an exit code.
       */
      silentSeconds?: never;
      /**
       * The last lines it printed, as a terminal shows them.
       */
      outputTail: string;
    }
  | {
      /**
       * The signal's name.
       */
      signal: string;
      /**
       * Never present beside a signal.
       */
      exitCode?: never;
      /**
       * Never present beside a signal.
       */
      silentSeconds?: never;
      /**
       * The last lines it printed, as a terminal shows them.
       */
      outputTail: string;
    }
  | {
      /**
       * How long it answered nothing before the daemon ended it, in seconds.
       */
      silentSeconds: number;
      /**
       * Never present beside a silence.
       */
      exitCode?: never;
      /**
       * Never present beside a silence.
       */
      signal?: never;
      /**
       * The last lines it printed, as a terminal shows them.
       */
      outputTail: string;
    };
/**
 * Why the daemon itself ended a run `stopped`: the run passed the token limit the person set, the
 * person stopped it with every other agent, the person stopped the service before the run started,
 * the person removed every message the run was queued for, or a turn its provider started took the
 * session's turn before the run reached the provider.
 */
export type StopTrigger = "tokenLimit" | "stopAll" | "daemonStop" | "messagesRemoved" | "turnTaken";
/**
 * One run state transition as `agent.run.subscribe` delivers it, tagged on its new state, with its
 * new run version; only a transition into `failed` carries a failure cause or a process exit with
 * its provider, and only one into `interrupted` or `stopped` carries the daemon's own trigger.
 * `sessionId` is carried by the subscription's scope, not repeated per event.
 */
export type RunStateChangeEvent =
  | {
      newState: "starting";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "running";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "waitingForApproval";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "waitingForInput";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "pausing";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "paused";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "completed";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "interrupted";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Why the daemon itself interrupted the run; absent when it did not.
       */
      trigger?: InterruptReason;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "stopped";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * Never present outside `failed`.
       */
      failureCause?: never;
      /**
       * Never present outside `failed`.
       */
      processExit?: never;
      /**
       * Never present outside `failed`.
       */
      provider?: never;
      /**
       * Why the daemon itself stopped the run; absent when it did not.
       */
      trigger?: StopTrigger;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    }
  | {
      newState: "failed";
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run version after the transition, which clients pass back as
       * `expectedRunVersion`.
       */
      runVersion: number;
      /**
       * The state it left.
       */
      previousState: RunState;
      /**
       * Why the run failed.
       */
      failureCategory?: RunFailureCategory;
      /**
       * Why the run needs recovery.
       */
      recoveryCondition?: RecoveryCondition;
      /**
       * The provider's own words on why it failed the run, shown whole and never parsed.
       */
      providerFailureDetail?: string;
      /**
       * Present only on a terminal the daemon itself closed, which is never a crash.
       */
      intendedClose?: true;
      /**
       * The effective posture, stamped only on `running`, where it and the workspace root
       * are final.
       */
      executionPosture?: ExecutionPosture;
      /**
       * The run's typed failure cause.
       */
      failureCause?: RunFailureCause;
      /**
       * How the provider process ended under the turn, where it ended on its own and how it
       * ended was read.
       */
      processExit?: ProcessExit;
      /**
       * The provider whose process ended under the turn, on every end of a lead by that end,
       * with or without `processExit`.
       */
      provider?: ProviderId;
      /**
       * Never present outside `interrupted` and `stopped`.
       */
      trigger?: never;
      /**
       * When the transition happened.
       */
      timestamp: WireInstant;
    };
/**
 * The run stream carries changes of state, rollbacks, recovery questions and answers, and live
 * safety holds and session sends. Their closed members keep the deliveries apart.
 */
export type RunStateStreamEvent =
  | RunStateChangeEvent
  | AgentRunRolledBackEvent
  | RunRecoveryPrompt
  | AgentRunRecoveryResolvedPayload
  | RunSafetyBufferingUpdatedPayload
  | RunSessionSend;
/**
 * The value of each `agent.run.subscribe` notify: the changes since the previous frame, or
 * the mark that the stream was moved to the log's head.
 */
export type RunStateStreamFrame =
  | {
      kind: "changes";
      /**
       * The changes, oldest first.
       *
       * @minItems 1
       * @maxItems 50
       */
      changes: [RunStateStreamChange, ...RunStateStreamChange[]];
    }
  | {
      kind: "behind";
      /**
       * The head the stream carries on from.
       */
      headCursor: EventCursor;
    };
/**
 * What the service found when it compared the resumed conversation with the session's record.
 */
export type RunRecoveryQuestion =
  | {
      kind: "providerAhead";
      /**
       * Opening message of the last agreed turn, or the start of the log before any agreement.
       */
      anchorCursor: EventCursor;
      /**
       * When the discrepancy is within a recorded turn, cut before its opening instead.
       */
      cutBeforeCursor?: EventCursor;
    }
  | {
      kind: "terminalChanged";
      /**
       * The provider's last surviving entry on the original conversation.
       */
      terminalTip: string;
      /**
       * Fingerprint of the record and the compared desktop position.
       */
      revision: string;
      /**
       * New terminal turns on that branch.
       */
      terminalTurns: number;
    }
  | {
      kind: "daemonAhead";
      /**
       * How many turns are missing from the provider's context.
       */
      missingTurns: number;
    };
/**
 * The person's answer when a resumed conversation and the service's record disagree. Provider
 * ahead: `keepProvider` keeps what it did, `undoToAgreed` cuts back to where both agree.
 * Service ahead: `continueProvider` goes on from the provider's record, `handOver` starts a new
 * conversation with the hand-over brief.
 */
export type RunRecoveryChoice = "keepProvider" | "undoToAgreed" | "continueProvider" | "handOver";
/**
 * A decision can settle a run, return a composed undo or require fresh consent.
 */
export type AgentRunRecoveryResolveResponse =
  | {
      kind: "resolved";
      /**
       * The run after settlement.
       */
      run: AgentRunControlResponse;
    }
  | {
      kind: "previewChanged";
      /**
       * The current review of the same question.
       */
      review: AgentRunRecoveryPreviewResponse;
    }
  | {
      kind: "undo";
      /**
       * The ordinary restore result, including any returned draft.
       */
      result: SessionRestoreOutcome;
    };
/**
 * Look up the exact request with its original recipient and method.
 */
export type AgentQueueItemReceiptRequest =
  | {
      kind: "message";
      /**
       * The unexpanded send.
       */
      request: AgentQueueItemCreateRequest;
    }
  | {
      kind: "steer";
      /**
       * The original steer.
       */
      request: AgentChildRunSteerRequest;
    };

/**
 * A run rewound to an earlier run position, carried on `agent.run.subscribe`, and the stored
 * `agent.run.rolledBack` payload. It is not a state transition, so it has no previous or new
 * state, and it carries no tag: its closed members keep it apart from the state change.
 */
export interface AgentRunRolledBackEvent {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run rewound.
   */
  runId: RunId;
  /**
   * The run version after the rollback advanced it.
   */
  runVersion: number;
  /**
   * The run position the run landed at, counting the person's messages the run took (a turn's
   * opening or a steer), not turns: the request's target, or the landing the driver confirmed
   * when that differs.
   */
  targetPosition: SourcePosition;
}
/**
 * Where one call's send stands, including the receiving provider's reason when it refused.
 */
export interface RunSessionSend {
  /**
   * The sending session.
   */
  sessionId: SessionId;
  /**
   * The run that sent the message.
   */
  runId: RunId;
  /**
   * The sending call in that run.
   */
  toolCallId: ToolCallId;
  /**
   * The receiving session.
   */
  peerSessionId: SessionId;
  /**
   * The last observed delivery state.
   */
  state: SessionMessageState;
  /**
   * The provider's words for a refusal or failure.
   */
  reason?: string;
}
/**
 * One change on `agent.run.subscribe`: the delivery and the cursor of the event it came from, or,
 * for the provider's safety hold, which the session's history never records, the session's
 * newest cursor when it went out.
 */
export interface RunStateStreamChange {
  /**
   * The position.
   */
  cursor: EventCursor;
  /**
   * The delivery.
   */
  event: RunStateStreamEvent;
}
/**
 * Pauses a run. Not an intervention, but guarded by the same mandatory `expectedRunVersion`.
 */
export interface AgentRunPauseRequest {
  /**
   * The run.
   */
  targetRunId: RunId;
  /**
   * The run version the caller last saw.
   */
  expectedRunVersion: number;
}
/**
 * Resumes a pause or continues a step-limit interruption, guarded by the same mandatory `expectedRunVersion`.
 */
export interface AgentRunResumeRequest {
  /**
   * The run.
   */
  targetRunId: RunId;
  /**
   * The run version the caller last saw.
   */
  expectedRunVersion: number;
}
/**
 * The run's state after a run-control call and its advanced `runVersion`, so the caller can guard
 * its next request without reading `agent.run.subscribe`.
 */
export interface AgentRunControlResponse {
  /**
   * The run.
   */
  runId: RunId;
  /**
   * Its state now.
   */
  newState: RunState;
  /**
   * Its run version now.
   */
  runVersion: number;
  /**
   * Only on resume, when the provider withdrew the held call before it could be released.
   */
  holdLost?: true;
}
/**
 * The question a resumed run is waiting for a person to answer.
 */
export interface AgentRunRecoveryRequestedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The halted run or the completed run holding the original binding.
   */
  runId: RunId;
  /**
   * The provider whose record differs.
   */
  provider: ProviderId;
  /**
   * The affected native conversation, absent on the lead.
   */
  subagentId?: SubagentId;
  /**
   * Why the provider cannot remove just the extra work.
   */
  undoUnavailable?: string;
  /**
   * Which record is ahead and where.
   */
  question: RunRecoveryQuestion;
}
/**
 * A range the provider's record lacks, up to this event, exclusive.
 */
export interface AgentRunRecoveryStepsUnseenPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run the rows belong to.
   */
  runId: RunId;
  /**
   * The provider whose record lacks these steps.
   */
  provider: ProviderId;
  /**
   * First event outside the agent's context, inclusive.
   */
  fromSequence: number;
}
/**
 * A question delivered on the run stream, including after reconnect. Its event id
 * stays the same when a current-state replay carries the newest stream cursor.
 */
export interface RunRecoveryPrompt {
  /**
   * Original request event.
   */
  questionId: string;
  /**
   * The exact stored question.
   */
  recovery: AgentRunRecoveryRequestedPayload;
  /**
   * An interrupted undo or hand-over can only retry that action.
   */
  interrupted: boolean;
}
/**
 * Read the effects of undoing to the point held by this question.
 */
export interface AgentRunRecoveryPreviewRequest {
  /**
   * The run whose history diverged.
   */
  runId: RunId;
  /**
   * Original request event.
   */
  questionId: string;
}
/**
 * What the question would undo now, with the revision the person can accept.
 */
export interface AgentRunRecoveryPreviewResponse {
  /**
   * The agreed position selected by the service.
   */
  target: SessionRestoreTarget;
  /**
   * The same effects and stops as an ordinary undo to that position.
   */
  preview: SessionRestorePreviewResponse;
  /**
   * Digest of the request event id, position and entire preview.
   */
  previewDigest: Sha256Hex;
}
/**
 * Consent to exactly one reviewed undo, with shared files left out by default.
 */
export interface RunRecoveryUndo {
  /**
   * Covers the reviewed file comparisons and the work that would stop.
   */
  previewDigest: Sha256Hex;
  /**
   * The person opted in to restoring other sessions' changes in that preview.
   */
  includeAlsoChanged: boolean;
  /**
   * When a restart was offered, the full set of stops the person agreed to.
   */
  restartStops?: SessionRestoreStops;
}
/**
 * Answers the recovery question a restart left a run halted on (`agent.run.recovery.resolve`).
 */
export interface AgentRunRecoveryResolveRequest {
  /**
   * The run.
   */
  runId: RunId;
  /**
   * The event the person answered, unchanged by a reconnect.
   */
  questionId: string;
  /**
   * A terminal answer addresses only the reviewed pair of histories.
   */
  revision?: string;
  /**
   * The person's answer.
   */
  choice: RunRecoveryChoice;
  /**
   * Required only when the person chose to undo.
   */
  undo?: RunRecoveryUndo;
}
/**
 * The payload of `agent.run.recovery.resolved`: which choice settled the question.
 */
export interface AgentRunRecoveryResolvedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  runId: RunId;
  /**
   * The answer that settled it.
   */
  choice: RunRecoveryChoice;
}
/**
 * A historical boundary and the native counts reported for imported messages.
 * It has no proven billing identity and never enters live pricing.
 */
export interface TerminalHistory {
  /**
   * Last imported position on the original conversation.
   */
  tip: string;
  /**
   * Uncached input tokens, when known.
   */
  input?: number;
  /**
   * Input read from cache tokens, when known.
   */
  cacheRead?: number;
  /**
   * Input written to cache tokens, when known.
   */
  cacheWrite?: number;
  /**
   * Output tokens, when known.
   */
  output?: number;
}
/**
 * Steps recovered after restart or complete historical turns added on return from a terminal.
 */
export interface AgentRunRecoveryStepsAddedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  runId: RunId;
  /**
   * Optional boundary of the historical turns committed in this import.
   */
  terminal?: TerminalHistory;
  /**
   * The number of recovered steps or terminal turns.
   */
  count: number;
  /**
   * The provider whose record they came from.
   */
  provider: ProviderId;
}
/**
 * Opens a session's run state stream: every run in the session, the lead and each child, which
 * the caller fans out by `runId`. With `afterCursor`, the stream first replays each change the
 * session's record holds after that cursor, then follows live; without it, it follows from now.
 */
export interface AgentRunSubscribeRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Replay from after this position.
   */
  afterCursor?: EventCursor;
}
/**
 * The original queue or addressed delivery id, absent only when no send was accepted.
 */
export interface AgentQueueItemReceiptResponse {
  /**
   * A failed read or a mismatched request refuses the query instead of reporting absence.
   */
  queueItemId: QueueItemId | null;
}

export {
  validateAgentRunRecoveryRequestedPayload,
  validateAgentRunRecoveryResolvedPayload,
  validateAgentRunRecoveryStepsAddedPayload,
  validateAgentRunRecoveryStepsUnseenPayload,
  validateAgentRunRolledBackEvent,
  validateProcessExit,
  validateRunFailureCategory,
  validateRunRecoveryChoice,
  validateRunRecoveryPrompt,
  validateRunRecoveryQuestion,
  validateRunStateChangeEvent,
  validateStopTrigger,
  validateTerminalHistory,
} from "../checks/run/control.js";

/** The methods of {@link RUN_CONTROL_METHOD_DESCRIPTORS}, each with its kind. */
export interface RunControlMethodDescriptors {
  readonly "agent.queueItem.create": {
    readonly method: "agent.queueItem.create";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "agent.queueItem.receipt": {
    readonly method: "agent.queueItem.receipt";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.queueItem.list": {
    readonly method: "agent.queueItem.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.queueItem.cancel": {
    readonly method: "agent.queueItem.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.queueItem.reorder": {
    readonly method: "agent.queueItem.reorder";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.queueItem.subscribe": {
    readonly method: "agent.queueItem.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.intervene": {
    readonly method: "agent.run.intervene";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.pause": {
    readonly method: "agent.run.pause";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.resume": {
    readonly method: "agent.run.resume";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.subscribe": {
    readonly method: "agent.run.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.childRun.steer": {
    readonly method: "agent.childRun.steer";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "agent.childRun.interrupt": {
    readonly method: "agent.childRun.interrupt";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "agent.childRun.paused.update": {
    readonly method: "agent.childRun.paused.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.childRun.stopAll": {
    readonly method: "agent.childRun.stopAll";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.recovery.preview": {
    readonly method: "agent.run.recovery.preview";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.recovery.resolve": {
    readonly method: "agent.run.recovery.resolve";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.refusalChoice.resolve": {
    readonly method: "agent.run.refusalChoice.resolve";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.run.usageCreditsChoice.resolve": {
    readonly method: "agent.run.usageCreditsChoice.resolve";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link RUN_CONTROL_METHOD_DESCRIPTORS}. */
export interface RunControlMethodTypes {
  readonly "agent.queueItem.create": {
    readonly params: AgentQueueItemCreateRequest;
    readonly result: AgentQueueItemCreateResponse;
  };
  readonly "agent.queueItem.receipt": {
    readonly params: AgentQueueItemReceiptRequest;
    readonly result: AgentQueueItemReceiptResponse;
  };
  readonly "agent.queueItem.list": {
    readonly params: AgentQueueItemListRequest;
    readonly result: AgentQueueItemListResponse;
  };
  readonly "agent.queueItem.cancel": {
    readonly params: AgentQueueItemCancelRequest;
    readonly result: AgentQueueItemCancelResponse;
  };
  readonly "agent.queueItem.reorder": {
    readonly params: AgentQueueItemReorderRequest;
    readonly result: AgentQueueItemListResponse;
  };
  readonly "agent.queueItem.subscribe": {
    readonly params: AgentQueueItemSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: RunQueueStreamFrame;
  };
  readonly "agent.run.intervene": {
    readonly params: AgentRunInterveneRequest;
    readonly result: AgentRunInterveneResponse;
  };
  readonly "agent.run.pause": {
    readonly params: AgentRunPauseRequest;
    readonly result: AgentRunControlResponse;
  };
  readonly "agent.run.resume": {
    readonly params: AgentRunResumeRequest;
    readonly result: AgentRunControlResponse;
  };
  readonly "agent.run.subscribe": {
    readonly params: AgentRunSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: RunStateStreamFrame;
  };
  readonly "agent.childRun.steer": {
    readonly params: AgentChildRunSteerRequest;
    readonly result: AgentQueueItemCreateResponse;
  };
  readonly "agent.childRun.interrupt": {
    readonly params: AgentChildRunInterruptRequest;
    readonly result: AgentChildRunInterruptResponse;
  };
  readonly "agent.childRun.paused.update": {
    readonly params: AgentChildRunPausedUpdateRequest;
    readonly result: AgentChildRunPausedUpdateResponse;
  };
  readonly "agent.childRun.stopAll": {
    readonly params: AgentChildRunStopAllRequest;
    readonly result: AgentChildRunStopAllResponse;
  };
  readonly "agent.run.recovery.preview": {
    readonly params: AgentRunRecoveryPreviewRequest;
    readonly result: AgentRunRecoveryPreviewResponse;
  };
  readonly "agent.run.recovery.resolve": {
    readonly params: AgentRunRecoveryResolveRequest;
    readonly result: AgentRunRecoveryResolveResponse;
  };
  readonly "agent.run.refusalChoice.resolve": {
    readonly params: AgentRunRefusalChoiceResolveRequest;
    readonly result: AgentRunControlResponse;
  };
  readonly "agent.run.usageCreditsChoice.resolve": {
    readonly params: AgentRunUsageCreditsChoiceResolveRequest;
    readonly result: AgentRunControlResponse;
  };
}
/**
 * The run-control methods: the queue, interventions, pause and resume, the state stream, a
 * child's own controls, the recovery question and the provider's choices a run waits on.
 */
export const RUN_CONTROL_METHOD_DESCRIPTORS: RunControlMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "agent.queueItem.create": /* @__PURE__ */ Object.freeze({
      method: "agent.queueItem.create",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "agent.queueItem.receipt": /* @__PURE__ */ Object.freeze({
      method: "agent.queueItem.receipt",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.queueItem.list": /* @__PURE__ */ Object.freeze({
      method: "agent.queueItem.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.queueItem.cancel": /* @__PURE__ */ Object.freeze({
      method: "agent.queueItem.cancel",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.queueItem.reorder": /* @__PURE__ */ Object.freeze({
      method: "agent.queueItem.reorder",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.queueItem.subscribe": /* @__PURE__ */ Object.freeze({
      method: "agent.queueItem.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.run.intervene": /* @__PURE__ */ Object.freeze({
      method: "agent.run.intervene",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "agent.run.pause": /* @__PURE__ */ Object.freeze({
      method: "agent.run.pause",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.run.resume": /* @__PURE__ */ Object.freeze({
      method: "agent.run.resume",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.run.subscribe": /* @__PURE__ */ Object.freeze({
      method: "agent.run.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.childRun.steer": /* @__PURE__ */ Object.freeze({
      method: "agent.childRun.steer",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "agent.childRun.interrupt": /* @__PURE__ */ Object.freeze({
      method: "agent.childRun.interrupt",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "agent.childRun.paused.update": /* @__PURE__ */ Object.freeze({
      method: "agent.childRun.paused.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.childRun.stopAll": /* @__PURE__ */ Object.freeze({
      method: "agent.childRun.stopAll",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.run.recovery.preview": /* @__PURE__ */ Object.freeze({
      method: "agent.run.recovery.preview",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.run.recovery.resolve": /* @__PURE__ */ Object.freeze({
      method: "agent.run.recovery.resolve",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.run.refusalChoice.resolve": /* @__PURE__ */ Object.freeze({
      method: "agent.run.refusalChoice.resolve",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "agent.run.usageCreditsChoice.resolve": /* @__PURE__ */ Object.freeze({
      method: "agent.run.usageCreditsChoice.resolve",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
