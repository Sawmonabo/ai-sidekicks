// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The `agent.run.queued` payload: a run's creation, and the one durable record of how it came to be.

import type { AgentDefinitionId, AgentId } from "../agent/definition.js";
import type { AgentSubscribeEntry } from "../agent/methods.js";
import type { ChildHandle } from "../agent/tree.js";
import type { OrchestrationRunConfig } from "../orchestration.js";
import type { ProviderAccountId } from "../provider/account/record.js";
import type { ProviderId } from "../provider/id.js";
import type { ToolCallId } from "../provider/tool-call.js";
import type { PermissionLevel } from "../session/controls/methods.js";
import type { SessionId } from "../session/id.js";
import type { WorkflowStepKey } from "../workflow/run/step/record.js";
import type { RunId } from "./id.js";
import type { QueueItemId } from "./queue.js";
import type { SubagentId } from "./subagent.js";

/**
 * How a child run was reached: a provider's own subagent, a run another agent asked for through
 * the bridge, or a workflow step. Internal to the agent index; the screen never shows it.
 */
export type ChildRunProvenance = "providerSubagent" | "bridgeRun" | "workflowStep";
/**
 * What the provider or caller established about one model or effort value.
 */
export type RunSettingSource =
  | "savedDefault"
  | "requested"
  | "resolvedAtLaunch"
  | "configured"
  | "rerouted"
  | "execution";
/**
 * A run created and placed in the queue. It names its agent exactly once: by id for an agent
 * already in the session, or as the agent minted with this run.
 */
export type AgentRunQueuedPayload =
  | {
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run's version at creation.
       */
      runVersion: number;
      /**
       * Always `queued`.
       */
      newState: "queued";
      /**
       * The agent.
       */
      agentId: AgentId;
      /**
       * Only a run for an agent minted with this run carries it.
       */
      resolvedAgent?: never;
      /**
       * The provider's own helper the run is for; present only on a run reached as
       * `providerSubagent`.
       */
      providerChild?: ProviderChildStart;
      /**
       * The run this one is a child of.
       */
      parentRunId?: RunId;
      /**
       * How the child was reached; present with `parent_run_id`.
       */
      reachedBy?: ChildRunProvenance;
      /**
       * The limits admission resolved, the request's own else the session's default, so a
       * rebuild restores them even if the defaults change mid-run.
       */
      effectiveRunConfig?: OrchestrationRunConfig;
      /**
       * The model family as of admission, which derived pricing keys off.
       */
      admittedModelFamily?: string;
      /**
       * The account the run was admitted against, resolved before its provider is called.
       */
      admittedProviderAccountId: ProviderAccountId;
    }
  | {
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The run.
       */
      runId: RunId;
      /**
       * The run's version at creation.
       */
      runVersion: number;
      /**
       * Always `queued`.
       */
      newState: "queued";
      /**
       * The agent the run mints.
       */
      resolvedAgent: AgentSubscribeEntry;
      /**
       * How to resume the step when a workflow created this run.
       */
      workflow?: WorkflowAgentOpening;
      /**
       * Only a run for an agent already in the session names it by id.
       */
      agentId?: never;
      /**
       * Only a run reached as a provider's own helper names that helper.
       */
      providerChild?: never;
      /**
       * The run this one is a child of.
       */
      parentRunId?: RunId;
      /**
       * How the child was reached; present with `parent_run_id`.
       */
      reachedBy?: ChildRunProvenance;
      /**
       * The limits admission resolved, the request's own else the session's default, so a
       * rebuild restores them even if the defaults change mid-run.
       */
      effectiveRunConfig?: OrchestrationRunConfig;
      /**
       * The model family as of admission, which derived pricing keys off.
       */
      admittedModelFamily?: string;
      /**
       * The account the run was admitted against, resolved before its provider is called.
       */
      admittedProviderAccountId: ProviderAccountId;
    };

/**
 * Model and effort can come from different observations. Omit an unknown source.
 */
export interface RunSettingSources {
  /**
   * Evidence for the model.
   */
  model?: RunSettingSource;
  /**
   * Evidence for the reasoning effort, including an explicit report of no level.
   */
  effort?: RunSettingSource;
}
/**
 * A helper the workflow lead can call, with only that member's binding overrides.
 */
export interface WorkflowTeamMember {
  /**
   * The saved agent to start.
   */
  definition: AgentDefinitionId;
  /**
   * The provider settings changed on this row.
   */
  binding?: {
    [k: string]: unknown | undefined;
  };
}
/**
 * A workflow step's run, including the settings a restart must take from its creation.
 */
export interface WorkflowAgentOpening {
  /**
   * The node's precise execution and attempt in the parent workflow.
   */
  step: WorkflowStepKey;
  /**
   * The run's own opening, reused when a spent account can take its turn again.
   */
  messageId: QueueItemId;
  /**
   * The workflow's working directory, including for a run with no checkout.
   */
  workingFolder: string;
  /**
   * The level the provider runs at after any fallback.
   */
  permissionLevel: PermissionLevel;
  /**
   * Helpers the lead may ask for work, retained if its account pauses.
   */
  helpers?: WorkflowTeamMember[];
  /**
   * The schema the step asks its provider to answer in.
   */
  outputSchema?: {
    [k: string]: unknown | undefined;
  };
  /**
   * The time allowed after the run starts, in milliseconds.
   */
  timeoutMs?: number;
}
/**
 * A provider's own helper as the run it starts names it: the handle the daemon minted for it, the
 * ids its provider gave it and its parent, the ask it was started with, and the model and effort
 * the start names.
 */
export interface ProviderChildStart {
  /**
   * The handle the daemon minted for the helper at its first start.
   */
  childHandle: ChildHandle;
  /**
   * The provider that started the helper.
   */
  provider: ProviderId;
  /**
   * The provider's own id for the helper.
   */
  subagentId: SubagentId;
  /**
   * The provider's id for the helper it runs under; absent under the lead.
   */
  parentSubagentId?: SubagentId;
  /**
   * The handle of the helper it runs under; absent under the lead or where no node holds it.
   */
  parentChildHandle?: ChildHandle;
  /**
   * The name its provider gave it, where the provider names helpers.
   */
  name?: string;
  /**
   * The role its provider started it in.
   */
  role?: string;
  /**
   * Its path in its provider's tree, where the provider keeps one.
   */
  providerPath?: string;
  /**
   * The ask its provider started it with, whole, where the start names one.
   */
  ask?: string;
  /**
   * The model its provider started it on, where the start names one.
   */
  modelId?: string;
  /**
   * The reasoning effort its provider started it at, in the provider's own word, where the start
   * names one.
   */
  effort?: string;
  /**
   * Where the launch values came from.
   */
  settingSources?: RunSettingSources;
  /**
   * The provider's call that started this run of the helper, where the provider names one.
   */
  startCallId?: ToolCallId;
}

export {
  validateAgentRunQueuedPayload,
  validateChildRunProvenance,
  validateProviderChildStart,
  validateRunSettingSource,
  validateRunSettingSources,
  validateWorkflowAgentOpening,
  validateWorkflowTeamMember,
} from "../checks/run/queued.js";
