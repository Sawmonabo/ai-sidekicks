// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A session's live agents as a client reads and moves them, and the live agents' method table, which also carries the definition verbs.

import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse, SubscriptionId } from "../jsonrpc/streaming.js";
import type { ObservedProviderOption, ProviderOptionSetting } from "../provider/declaration.js";
import type { ProviderOutputSpeedState } from "../provider/driver/output-speed.js";
import type { ProviderId } from "../provider/id.js";
import type { FirstSendDestination } from "../run/queue.js";
import type { SessionId } from "../session/id.js";
import type {
  AgentDefinitionCreateCall,
  AgentDefinitionDeleteResponse,
  AgentDefinitionExportRequest,
  AgentDefinitionExportResponse,
  AgentDefinitionImportCall,
  AgentDefinitionListRequest,
  AgentDefinitionPageRequest,
  AgentDefinitionPageResponse,
  AgentDefinitionReceipt,
  AgentDefinitionSelection,
  AgentDefinitionSubscribeRequest,
  AgentDefinitionUpdateCall,
  AgentId,
  AgentProviderBinding,
  AgentResolvedConfiguration,
} from "./definition.js";
import type {
  AgentBindingSwitchDisposition,
  AgentBindingSwitchPending,
  EffortToggleSelection,
} from "./provider-binding.js";
import type { AgentTreeMember } from "./tree.js";

/**
 * The session whose agents `agent.subscribe` streams.
 */
export interface AgentSubscribeRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * One agent in the session.
 */
export interface AgentSubscribeEntry {
  /**
   * The agent.
   */
  agentId: AgentId;
  /**
   * Its name.
   */
  name: string;
  /**
   * The binding it runs under now, never the pending one.
   */
  binding: AgentProviderBinding;
  /**
   * The effort the live provider reports applying, absent until it names a level.
   */
  observedEffort?: string;
  /**
   * The speed the provider declared on the live binding; absent until it declares one.
   */
  observedOutputSpeed?: ProviderOutputSpeedState;
  /**
   * The session options as the provider reports them on the live binding; absent where
   * no binding is live or its driver declares none, never read as off.
   *
   * @minItems 1
   */
  observedOptions?: [ObservedProviderOption, ...ObservedProviderOption[]];
  /**
   * Present exactly while a switch waits, so every client learns of it, after a
   * restart too.
   */
  pendingSwitch?: AgentBindingSwitchPending;
  /**
   * The saved definition or the tool restrictions applied to a general-purpose subagent.
   */
  resolvedConfiguration?: AgentResolvedConfiguration;
  /**
   * From the lead down to this agent's parent; empty for the lead.
   */
  ancestry: AgentTreeMember[];
  /**
   * When it joined the session.
   */
  createdAt: WireInstant;
}
/**
 * `agent.subscribe`'s acknowledgment: the subscription and the session's agents as they stand.
 * Every later emission is one [`AgentSubscribeEntry`] as it changes, so a switch in flight and its
 * settlement reach every window and device.
 */
export interface AgentSubscribeResponse {
  /**
   * The subscription.
   */
  subscriptionId: SubscriptionId;
  /**
   * The session's agents.
   */
  agents: AgentSubscribeEntry[];
}
/**
 * Moves a running agent's model, window, effort, speed, session options or provider: an omitted
 * member is unchanged and at least one moves, settled by the binding events. A provider switch
 * applies at the end of the run in flight; the account is no member, since it follows the
 * provider's current account. A model move names its window.
 */
export interface AgentConfigUpdateRequest {
  /**
   * The agent.
   */
  agentId: AgentId;
  /**
   * For an edited retry, require the draft's previous destination before applying the change.
   */
  firstSend?: FirstSendDestination;
  /**
   * The provider.
   */
  providerName?: ProviderId;
  /**
   * The model.
   */
  modelId?: string;
  /**
   * The effort.
   */
  effort?: string;
  /**
   * Present for a session-only effort command. Manual choices remain independent.
   */
  effortToggle?: EffortToggleSelection;
  /**
   * The speed.
   */
  outputSpeed?: string;
  /**
   * Values of the session options the target driver declares; an option left out keeps its
   * value. The daemon checks each against the driver's declaration: an option the driver does
   * not declare, or a value outside its declaration, is refused `agent.providerAxisInvalid`.
   *
   * @minItems 1
   */
  options?: [ProviderOptionSetting, ...ProviderOptionSetting[]];
  /**
   * The window in tokens, or `null` back to the model's default.
   */
  largerWindow?: number | null;
  /**
   * Interrupt the run first and hold the request open until the switch settles.
   */
  interruptAndSwitch?: boolean;
}
/**
 * The switch the update became, and when the agent row recorded it.
 */
export interface AgentConfigUpdateResponse {
  /**
   * The agent.
   */
  agentId: AgentId;
  /**
   * When the row recorded it.
   */
  updatedAt: WireInstant;
  /**
   * The switch.
   */
  switch: AgentBindingSwitchDisposition;
}

export { validateAgentSubscribeEntry } from "../checks/agent/methods.js";

/** The methods of {@link AGENT_METHOD_DESCRIPTORS}, each with its kind. */
export interface AgentMethodDescriptors {
  readonly "agent.subscribe": {
    readonly method: "agent.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.config.update": {
    readonly method: "agent.config.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.list": {
    readonly method: "agent.definition.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.subscribe": {
    readonly method: "agent.definition.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.page": {
    readonly method: "agent.definition.page";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.create": {
    readonly method: "agent.definition.create";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.update": {
    readonly method: "agent.definition.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.delete": {
    readonly method: "agent.definition.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.export": {
    readonly method: "agent.definition.export";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.definition.import": {
    readonly method: "agent.definition.import";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link AGENT_METHOD_DESCRIPTORS}. */
export interface AgentMethodTypes {
  readonly "agent.subscribe": {
    readonly params: AgentSubscribeRequest;
    readonly result: AgentSubscribeResponse;
    readonly emission: AgentSubscribeEntry;
  };
  readonly "agent.config.update": {
    readonly params: AgentConfigUpdateRequest;
    readonly result: AgentConfigUpdateResponse;
  };
  readonly "agent.definition.list": {
    readonly params: AgentDefinitionListRequest;
    readonly result: AgentDefinitionReceipt;
  };
  readonly "agent.definition.subscribe": {
    readonly params: AgentDefinitionSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: AgentDefinitionReceipt;
  };
  readonly "agent.definition.page": {
    readonly params: AgentDefinitionPageRequest;
    readonly result: AgentDefinitionPageResponse;
  };
  readonly "agent.definition.create": {
    readonly params: AgentDefinitionCreateCall;
    readonly result: AgentDefinitionReceipt;
  };
  readonly "agent.definition.update": {
    readonly params: AgentDefinitionUpdateCall;
    readonly result: AgentDefinitionReceipt;
  };
  readonly "agent.definition.delete": {
    readonly params: AgentDefinitionSelection;
    readonly result: AgentDefinitionDeleteResponse;
  };
  readonly "agent.definition.export": {
    readonly params: AgentDefinitionExportRequest;
    readonly result: AgentDefinitionExportResponse;
  };
  readonly "agent.definition.import": {
    readonly params: AgentDefinitionImportCall;
    readonly result: AgentDefinitionReceipt;
  };
}
/**
 * The live agents' methods and the definition verbs. `agent.definition.subscribe` pins
 * a complete snapshot per revision or a single call result.
 */
export const AGENT_METHOD_DESCRIPTORS: AgentMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "agent.subscribe": /* @__PURE__ */ Object.freeze({
    method: "agent.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.config.update": /* @__PURE__ */ Object.freeze({
    method: "agent.config.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.list": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.subscribe": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.page": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.page",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.create": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.create",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.update": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.delete": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.delete",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.export": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.export",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.definition.import": /* @__PURE__ */ Object.freeze({
    method: "agent.definition.import",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});
