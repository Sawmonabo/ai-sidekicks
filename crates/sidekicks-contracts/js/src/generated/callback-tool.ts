// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The daemon's callback tools as the allowlist picker reads them.

import type { McpServerBindingRef } from "./mcp/server.js";
import type { ProviderId } from "./provider/id.js";

/**
 * Whether the catalog can identify the full effect of adding this grant.
 */
export type AgentToolStanding = "available" | "incomplete" | "saved";

/**
 * One callback tool. `name` is the name a provider sees; `label` is the words a person reads, the
 * one label the picker and the transcript both draw, and a tool without one is drawn as its name
 * in `PascalCase`.
 */
export interface CallbackToolEntry {
  /**
   * The name a provider sees.
   */
  name: string;
  /**
   * File spelling for each provider offering this callback. Portable definitions use `name`.
   */
  providerSelectors?: {
    [k: string]: string | undefined;
  };
  /**
   * The words a person reads.
   */
  label?: string;
  /**
   * What the tool does.
   */
  description: string;
}
/**
 * The editor's current bindings and inventory identities. These describe choices only.
 * Session startup resolves actual registrations independently.
 */
export interface AgentToolContext {
  /**
   * Supported bindings, empty before a provider is picked.
   */
  providers: ProviderId[];
  /**
   * The provider whose file syntax applies, even for an imported definition.
   */
  nativeProvider?: ProviderId;
  /**
   * Names from the saved definition, for identifying entries outside the inventory.
   */
  saved: string[];
  /**
   * Whether every server source answered.
   */
  serversComplete: boolean;
  /**
   * Identities only, without server configuration or credentials.
   */
  servers: McpServerBindingRef[];
}
/**
 * One selectable grant, including every effect of the same spelling on other bindings.
 */
export interface AgentToolChoice {
  /**
   * A saved spelling can still be removed while a read is incomplete.
   */
  standing: AgentToolStanding;
  /**
   * The exact value to store.
   */
  selector: string;
  /**
   * A second spelling that already grants the same whole server in a native file.
   */
  alternate?: string;
  /**
   * The choice caption without any transport qualification.
   */
  label: string;
  /**
   * The built-in group, when this is one provider's own tool.
   */
  provider?: ProviderId;
  /**
   * The callback whose description belongs with this choice.
   */
  callback?: string;
}
/**
 * Plain catalog consumers do not request the editor's provider-specific selections.
 */
export interface AgentCallbackToolListRequest {
  /**
   * The definition being edited, when asking for allowlist choices.
   */
  definition?: AgentToolContext;
}
/**
 * The daemon's callback tools.
 */
export interface AgentCallbackToolListResponse {
  /**
   * The tools.
   */
  tools: CallbackToolEntry[];
  /**
   * Selectable names for the requested definition, omitted for other callers.
   */
  choices?: AgentToolChoice[];
}

/** The methods of {@link CALLBACK_TOOL_METHOD_DESCRIPTORS}, each with its kind. */
export interface CallbackToolMethodDescriptors {
  readonly "agent.callbackTool.list": {
    readonly method: "agent.callbackTool.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link CALLBACK_TOOL_METHOD_DESCRIPTORS}. */
export interface CallbackToolMethodTypes {
  readonly "agent.callbackTool.list": {
    readonly params: AgentCallbackToolListRequest;
    readonly result: AgentCallbackToolListResponse;
  };
}
/** The `agent.callbackTool.*` methods. */
export const CALLBACK_TOOL_METHOD_DESCRIPTORS: CallbackToolMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "agent.callbackTool.list": /* @__PURE__ */ Object.freeze({
      method: "agent.callbackTool.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
