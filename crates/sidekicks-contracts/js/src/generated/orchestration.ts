// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The session's agent tree as a client reads it, run admission under an agent and its refusal record, and their two methods, `agent.run.create` and `agent.childRunLink.list`.

import type { AgentBindingOverrides, AgentDefinitionId, AgentId } from "./agent/definition.js";
import type { AgentTreeMember, ChildHandle } from "./agent/tree.js";
import type { SourceEpoch } from "./event/envelope.js";
import type { CompactionTrigger, ContextRequest } from "./event/usage.js";
import type { WireInstant } from "./internal/wire-scalars.js";
import type { ProviderId } from "./provider/id.js";
import type { ToolCallAction, ToolCallId } from "./provider/tool-call.js";
import type { Sha256Hex } from "./release-manifest.js";
import type { StopTrigger } from "./run/control.js";
import type { RunFailureCause } from "./run/failure-cause.js";
import type { RunId } from "./run/id.js";
import type { RunSettingSources } from "./run/queued.js";
import type { RunState } from "./run/state.js";
import type {
  SessionBudgetReadRequest,
  SessionBudgetState,
  SessionCostReceipt,
  SessionCostReceiptReadRequest,
  TokensPerRun,
  UsdMicros,
} from "./session/cost.js";
import type { SessionId } from "./session/id.js";

/**
 * Why the daemon itself interrupted a run: a step or spend limit the person set was reached, the
 * run's workflow phase was canceled, the daemon restarted under the run, or the person stopped the
 * service while the run was live. The person's own interrupt has none.
 */
export type InterruptReason =
  | "stepLimit"
  | "spendLimit"
  | "workflowPhaseCanceled"
  | "daemonRestart"
  | "daemonStop";
/**
 * `agent.run.create`: admits a run under an agent, called by the daemon's own paths and
 * the SDK, never by a screen control. No count limits admission or depth: a refusal is the
 * provider's own or an unresolved target. It names exactly one target.
 */
export type AgentRunCreateRequest =
  | {
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The agent.
       */
      targetAgentId: AgentId;
      /**
       * The person's instruction that opens the run.
       */
      content: string;
      /**
       * The key that makes a repeated create one run.
       */
      clientIdempotencyKey: string;
      /**
       * The run the new run is a child of.
       */
      parentRunId?: RunId;
      /**
       * The run's limits, over the session's defaults.
       */
      config?: OrchestrationRunConfig;
    }
  | {
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The definition.
       */
      targetDefinitionId: AgentDefinitionId;
      /**
       * Only the settings the caller changed for this use of the definition.
       */
      binding?: AgentBindingOverrides;
      /**
       * The person's instruction that opens the run.
       */
      content: string;
      /**
       * The key that makes a repeated create one run.
       */
      clientIdempotencyKey: string;
      /**
       * The run the new run is a child of.
       */
      parentRunId?: RunId;
      /**
       * The run's limits, over the session's defaults.
       */
      config?: OrchestrationRunConfig;
    };
/**
 * One child in the tree: a run of its own under an agent, linked to exactly one parent run, or a
 * provider's own helper inside its parent's run, addressed by its handle. No run is its own
 * parent.
 */
export type ChildRunLink =
  | {
      kind: "run";
      /**
       * The child run.
       */
      childRunId: RunId;
      /**
       * Its queue's handle.
       */
      childHandle: ChildHandle;
      /**
       * The child's version for run controls.
       */
      runVersion: number;
      /**
       * Its parent run; never the child itself.
       */
      parentRunId: RunId;
      /**
       * The agent it runs under.
       */
      agentId: AgentId;
      /**
       * The provider for commands now. The head describes the displayed run.
       */
      commandProvider: ProviderId;
      /**
       * Opaque revision of the provider conversation and payer selected for commands.
       */
      bindingRevision: Sha256Hex;
      /**
       * Its state.
       */
      state: RunState;
      /**
       * Its head.
       */
      head: ChildRunHead;
    }
  | {
      kind: "providerChild";
      /**
       * The helper's newest own run, whose transcript the pane opens.
       */
      childRunId: RunId;
      /**
       * The carrying run's version for helper controls.
       */
      runVersion: number;
      /**
       * The carrying run, addressed with the handle for controls.
       */
      runId: RunId;
      /**
       * Its handle.
       */
      childHandle: ChildHandle;
      /**
       * The original verified launch, even after the helper took another message.
       */
      launch?: HelperLaunch;
      /**
       * The helper it is a child of, when it is not the run's own.
       */
      parentChildHandle?: ChildHandle;
      /**
       * Its state.
       */
      state: RunState;
      /**
       * Whether its newest own run, still live, was moved to the background, where it runs on
       * while its lead carries on without waiting for it, and its lead has not waited on it
       * since; `false` wherever the provider has no such move.
       */
      isInBackground: boolean;
      /**
       * Its head.
       */
      head: ChildRunHead;
    };

/**
 * A run's own limits: `tokenLimit` is its `Tokens per run`, input and output together, absent
 * meaning unlimited. A request's override, and the value admission resolves and keeps on the
 * run's creation record.
 */
export interface OrchestrationRunConfig {
  /**
   * The run's token limit.
   */
  tokenLimit?: TokensPerRun;
}
/**
 * The admitted run.
 */
export interface AgentRunCreateResponse {
  /**
   * The run.
   */
  runId: RunId;
  /**
   * Its state.
   */
  state: RunState;
  /**
   * Its parent run.
   */
  parentRunId?: RunId;
}
/**
 * The `agent.run.rejected` payload: a run create admission refused. It names no run, because
 * a refusal leaves none. `reason` is the refusing error code, and `detail` its words.
 */
export interface AgentRunRejectedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The agent the run was aimed at.
   */
  targetAgentId?: AgentId;
  /**
   * The run it would have been a child of.
   */
  parentRunId?: RunId;
  /**
   * The refusing error code.
   */
  reason: string;
  /**
   * Its words.
   */
  detail?: string;
}
/**
 * `agent.childRunLink.list`: the session whose whole tree is read.
 */
export interface AgentChildRunLinkListRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * Why a child failed, as its `agent.run.failed` recorded it: the typed cause a reader words, and
 * the provider's own words, each where the failure carried one.
 */
export interface ChildRunFailureReason {
  /**
   * The typed cause.
   */
  failureCause?: RunFailureCause;
  /**
   * The provider's own words, shown whole and never parsed.
   */
  providerFailureDetail?: string;
}
/**
 * The tool call that first launched a provider helper, on the run that issued it.
 */
export interface HelperLaunch {
  /**
   * The original carrier.
   */
  runId: RunId;
  /**
   * The call on that carrier.
   */
  callId: ToolCallId;
  /**
   * The launch's epoch where its provider supplied a stamp.
   */
  sourceEpoch?: SourceEpoch;
}
/**
 * The latest reduction of this run's context. Its summary belongs only in the transcript.
 */
export interface ChildCompaction {
  /**
   * How many reductions this run has completed.
   */
  count: number;
  /**
   * What prompted the latest reduction, when reported.
   */
  trigger?: CompactionTrigger;
  /**
   * The provider's elapsed milliseconds.
   */
  durationMs?: number;
  /**
   * The observed size before the reduction.
   */
  preCompactionTokens?: number;
  /**
   * The observed size after the reduction.
   */
  postCompactionTokens?: number;
}
/**
 * Point-in-time readings from the current run of this child alone.
 */
export interface ChildContext {
  /**
   * Whether a reduction is in progress on the live run.
   */
  isCompacting: boolean;
  /**
   * Whether the provider indicated that the window was exceeded.
   */
  exceeded: boolean;
  /**
   * The provider's latest context size.
   */
  usedTokens?: number;
  /**
   * Capacity, only where known for this child.
   */
  windowTokens?: number;
  /**
   * The last request's breakdown before billing.
   */
  lastRequest?: ContextRequest;
  /**
   * The latest completed reduction on this run.
   */
  latestCompaction?: ChildCompaction;
}
/**
 * What a child's row and head read: its name, a helper's nickname, the ask it was dispatched
 * with, then the model, the effort as one word, its tool calls, tokens and spend, when it started
 * and ended, what it is doing, its result and why it failed, and its ancestry from the lead down
 * to its parent. Whether it waits on an approval is its link's state.
 */
export interface ChildRunHead {
  /**
   * The current run's own context, absent without a reading or compaction.
   */
  context?: ChildContext;
  /**
   * Why this run stopped, when its final report named a trigger.
   */
  stopTrigger?: StopTrigger;
  /**
   * The provider the child runs on.
   */
  providerName: ProviderId;
  /**
   * Whether the child can take a steer, including after a resumable end.
   */
  canSteer: boolean;
  /**
   * The name the row starts with: a run's agent's name, or for a provider's helper the role its
   * provider started it in, as the provider wrote it, never its nickname; `null` where neither
   * is stored.
   */
  agentName: string | null;
  /**
   * The nickname a provider gave its helper, apart from its name; absent on a run and where the
   * provider named none.
   */
  nickname?: string;
  /**
   * The ask it was dispatched with, whole, or for a helper whose provider's start carries no
   * ask, the task name it was spawned under, in words; `null` where its start recorded none.
   */
  ask: string | null;
  /**
   * The provider's short task description, if supplied apart from the ask.
   */
  task: string | null;
  /**
   * Where the model and effort on this run came from.
   */
  settingSources?: RunSettingSources;
  /**
   * The run's own model, omitted where unknown.
   */
  modelId?: string;
  /**
   * The effort, as one word.
   */
  effort?: string;
  /**
   * Its measured tool calls across the child's own runs.
   */
  toolCount: number | null;
  /**
   * Its measured tokens across the child's own runs.
   */
  tokens: number | null;
  /**
   * Its own spend, when priced.
   */
  spendUsdMicros: UsdMicros | null;
  /**
   * When it was first dispatched, even after a later message starts another run.
   */
  startedAt: WireInstant;
  /**
   * Start of the latest run for the elapsed clock, when different from `startedAt`.
   */
  runStartedAt?: WireInstant;
  /**
   * When its latest run ended, `null` while it is live.
   */
  endedAt: WireInstant | null;
  /**
   * What it is doing: the action of its newest call that recorded one, as that call's start
   * recorded it, or as its end named it where the start named no subject; kept once it ends,
   * `null` before its first.
   */
  activity: ToolCallAction | null;
  /**
   * Its final message once it ended, cut to [`CHILD_RUN_RESULT_MAX_LEN`] code points; `null`
   * while it is live or where it sent none.
   */
  result: string | null;
  /**
   * Why it failed, `null` unless it failed.
   */
  failureReason: ChildRunFailureReason | null;
  /**
   * The agents above it, empty for a step directly under a workflow run.
   */
  ancestry: AgentTreeMember[];
}
/**
 * A child run the daemon refused to create, folded from the session's refusal events. A refusal
 * leaves no run, queue item or link, so this fold is the only record of work that was asked for
 * and denied. `reason` is the refusing error code.
 */
export interface ChildRunRejection {
  /**
   * The run it would have been a child of.
   */
  parentRunId: RunId;
  /**
   * The agent it was aimed at.
   */
  targetAgentId?: AgentId;
  /**
   * The refusing error code.
   */
  reason: string;
  /**
   * Its words.
   */
  detail?: string;
  /**
   * When it was refused.
   */
  occurredAt: WireInstant;
}
/**
 * The agents badge's figures, supplied by the daemon because the screen may hold only part of
 * the list: the children running now, the children dispatched in all, and the children waiting
 * on an approval. Neither the live nor the waiting count exceeds the total.
 */
export interface ChildRunCounts {
  /**
   * The children running now.
   */
  live: number;
  /**
   * The children dispatched in all.
   */
  total: number;
  /**
   * The children waiting on an approval.
   */
  waiting: number;
}
/**
 * The working line a lead leaves frozen while its session still has running children.
 */
export interface InterruptedLead {
  /**
   * The lead's current run.
   */
  runId: RunId;
  /**
   * When its last turn began.
   */
  startedAt: WireInstant;
  /**
   * When it stopped.
   */
  interruptedAt: WireInstant;
  /**
   * Output tokens the provider reported for the turn.
   */
  tokensReceived: number;
  /**
   * The last action the turn started, if any.
   */
  activity?: ToolCallAction;
}
/**
 * One interrupted turn that still has live descendants.
 */
export interface InterruptedTurnCount {
  /**
   * The interruption or exchange message in the session's log.
   */
  rowId: string;
  /**
   * Descendants still running in branches dispatched by this turn.
   */
  live: number;
}
/**
 * The whole tree, its live counts, and the refused creates.
 */
export interface AgentChildRunLinkListResponse {
  /**
   * The tree.
   */
  children: ChildRunLink[];
  /**
   * The list's stop targets in dispatch order, including held helpers eligible for a final stop.
   */
  stopTargets: RunId[];
  /**
   * The badge's figures.
   */
  counts: ChildRunCounts;
  /**
   * Only interruptions whose live count is nonzero, in log order.
   */
  interruptedTurns: InterruptedTurnCount[];
  /**
   * The stopped working line, including when the opening page contains none of its events.
   */
  interruptedLead?: InterruptedLead;
  /**
   * The refused creates.
   */
  rejectedCreates: ChildRunRejection[];
}

export {
  validateAgentRunRejectedPayload,
  validateInterruptReason,
  validateOrchestrationRunConfig,
} from "./checks/orchestration.js";

/** The methods of {@link ORCHESTRATION_METHOD_DESCRIPTORS}, each with its kind. */
export interface OrchestrationMethodDescriptors {
  readonly "agent.run.create": {
    readonly method: "agent.run.create";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "agent.childRunLink.list": {
    readonly method: "agent.childRunLink.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.budget.read": {
    readonly method: "session.budget.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.costReceipt.read": {
    readonly method: "session.costReceipt.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link ORCHESTRATION_METHOD_DESCRIPTORS}. */
export interface OrchestrationMethodTypes {
  readonly "agent.run.create": {
    readonly params: AgentRunCreateRequest;
    readonly result: AgentRunCreateResponse;
  };
  readonly "agent.childRunLink.list": {
    readonly params: AgentChildRunLinkListRequest;
    readonly result: AgentChildRunLinkListResponse;
  };
  readonly "session.budget.read": {
    readonly params: SessionBudgetReadRequest;
    readonly result: SessionBudgetState;
  };
  readonly "session.costReceipt.read": {
    readonly params: SessionCostReceiptReadRequest;
    readonly result: SessionCostReceipt;
  };
}
/**
 * The agent tree's read and run admission. The client re-reads the tree on each child
 * started or completed, run queued, create refused and run state change.
 */
export const ORCHESTRATION_METHOD_DESCRIPTORS: OrchestrationMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "agent.run.create": /* @__PURE__ */ Object.freeze({
      method: "agent.run.create",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "agent.childRunLink.list": /* @__PURE__ */ Object.freeze({
      method: "agent.childRunLink.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.budget.read": /* @__PURE__ */ Object.freeze({
      method: "session.budget.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.costReceipt.read": /* @__PURE__ */ Object.freeze({
      method: "session.costReceipt.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
