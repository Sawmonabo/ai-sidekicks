// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The draft lead read and the model, mode and command lists grouped by provider.

import type { AgentId } from "../../agent/definition.js";
import type { EffortScope } from "../../agent/provider-binding.js";
import type { ProjectId } from "../../project.js";
import type { PermissionLevel, SessionMode } from "../../session/controls/methods.js";
import type { SessionLead } from "../../session/directory.js";
import type { SessionId } from "../../session/id.js";
import type { SessionCompactionBound } from "../../session/inspector.js";
import type { ProviderAccountId } from "../account/record.js";
import type { ProviderId } from "../id.js";
import type { ProviderMode, ProviderModel } from "./capabilities.js";
import type { ProviderCommandBinding, ProviderCommandListResponse } from "./commands.js";

/**
 * The longest short identifier or label: a model's and a mode's id and name, and the words
 * in its capabilities, effort levels and output-speed levels.
 */
export const PROVIDER_WIRE_TOKEN_MAX_LEN = 128 as const;

/**
 * The longest opaque provider handle a client echoes back, roomier than a token, because
 * refusing a real handle would make a valid request unsendable.
 */
export const PROVIDER_WIRE_HANDLE_MAX_LEN = 256 as const;

/** The longest reason the person gives on an interrupt or a cancel. */
export const PROVIDER_WIRE_REASON_MAX_LEN = 512 as const;

/** The longest contract version a driver reports, where the daemon reads and stores it. */
export const PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN = 64 as const;

/** The refusal of a provider operation that outlived its deadline. */
export const PROVIDER_TIMEOUT_CODE = "provider.timeout" as const;

/** The provider is unavailable for this request. */
export const PROVIDER_UNAVAILABLE_CODE = "provider.unavailable" as const;

/**
 * A session uses its own account. A workflow can preview the account assigned to its
 * agent. The two scopes are mutually exclusive.
 */
export type ProviderModelListRequest =
  | {
      /**
       * The session whose lead selects the account.
       */
      sessionId?: SessionId;
    }
  | {
      /**
       * The provider and its registered account.
       */
      payer: ProviderCommandBinding;
    };
/**
 * One installed provider's outcome in the `provider.model.list` reply: its models, or the failure
 * its catalog's read answered, so one provider's outage never hides another's models. With no
 * session named, a missing or signed-out default account reports a failure. Each available
 * provider lists models once on its default account.
 */
export type ProviderModelReport =
  | {
      /**
       * The provider.
       */
      providerName: ProviderId;
      /**
       * Every model the provider lists, in its own order, with its id and display name.
       */
      models: ProviderModel[];
      /**
       * Only a failed read carries a failure.
       */
      failure?: never;
    }
  | {
      /**
       * The provider.
       */
      providerName: ProviderId;
      /**
       * Why the read failed.
       */
      failure: ProviderReadFailure;
      /**
       * Only a read catalog carries models.
       */
      models?: never;
    };
/**
 * One installed provider's outcome in the `provider.mode.list` reply: its modes, or the failure
 * their read answered, so one provider's outage never hides another's modes.
 */
export type ProviderModeReport =
  | {
      /**
       * The provider.
       */
      providerName: ProviderId;
      /**
       * Its modes.
       */
      modes: ProviderMode[];
      /**
       * Only a failed read carries a failure.
       */
      failure?: never;
    }
  | {
      /**
       * The provider.
       */
      providerName: ProviderId;
      /**
       * Why the read failed.
       */
      failure: ProviderReadFailure;
      /**
       * Only a read list carries modes.
       */
      modes?: never;
    };

/**
 * The lead's destination and optional model pick. An existing session supplies the folder and
 * bound account. A draft uses the named account or the provider's current account.
 */
export interface ProviderLeadReadRequest {
  /**
   * The provider the picker is reading.
   */
  provider: ProviderId;
  /**
   * Preview a fresh session from this plan's session. Its folder and the provider's
   * current account determine the destination, ignoring draft and live-session picks.
   */
  freshFromSessionId?: SessionId;
  /**
   * The account chosen for a draft, absent to follow the current account. A session uses its own.
   */
  providerAccountId?: ProviderAccountId;
  /**
   * The session whose current lead is being read, absent for a draft.
   */
  sessionId?: SessionId;
  /**
   * The attached project, absent for a chat.
   */
  projectId?: ProjectId;
  /**
   * The selected or remembered model.
   */
  modelId?: string;
  /**
   * The selected larger window, in tokens.
   */
  largerWindow?: number;
}
/**
 * The controls the session opened with, independent of later changes and current defaults.
 */
export interface SessionComposerStart {
  /**
   * The original choices, including defaults reported when the provider opened.
   */
  lead: SessionLead;
  /**
   * False if the model and window were a preview the provider never confirmed.
   */
  modelConfirmed: boolean;
  /**
   * The level the session actually started at.
   */
  permissionLevel: PermissionLevel;
  /**
   * The mode in effect on activation.
   */
  sessionMode: SessionMode;
}
/**
 * The lead's settings, resolved by its provider without sending a turn.
 */
export interface ProviderLeadReadResponse {
  /**
   * Available on the current session's lead read when its opening is known.
   */
  sessionStart?: SessionComposerStart;
  /**
   * The account and conversation to which a session effort command applies.
   */
  effortScope?: EffortScope;
  /**
   * The model the draft opens on.
   */
  modelId: string;
  /**
   * The larger window in tokens, absent for the model's default window.
   */
  largerWindow?: number;
  /**
   * The person's effort, or `null` where the provider chooses.
   */
  effort: string | null;
  /**
   * The permission level the project starts at.
   */
  permissionLevel: PermissionLevel;
  /**
   * Whether the provider starts in Build or Plan.
   */
  sessionMode: SessionMode;
  /**
   * The levels on this account, model and system, including a temporarily unavailable sandbox.
   */
  modes: PermissionLevel[];
  /**
   * The provider's own warning when it could not read settings and chose Read-only.
   */
  providerWarning?: string;
  /**
   * Whether it is Windows, rather than this account, that rules out Sandboxed.
   */
  sandboxUnavailableOnWindows?: boolean;
  /**
   * The provider's reason where Sandboxed is temporarily unavailable.
   */
  sandboxUnavailableReason?: string;
  /**
   * The model's window, threshold and known stops, or `null` until the provider reports them.
   */
  compaction: SessionCompactionBound | null;
  /**
   * The extra folders the person's own settings make writable in the sandbox.
   */
  additionalWritableFolders: string[];
}
/**
 * The request of `provider.mode.list`: the session whose level control reads the report.
 */
export interface ProviderModeListRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * Why one provider's models or modes could not be read: the refusal its read answered with, and
 * the provider's own words where it gave any.
 */
export interface ProviderReadFailure {
  /**
   * The refusal's code, as a JSON-RPC error's `data.type` carries it.
   */
  code: string;
  /**
   * What the provider said, where it said anything.
   */
  providerFailureDetail?: string;
}
/**
 * A provider whose catalog was read: its models, with no session named those its current
 * account's read listed.
 */
export interface ProviderModelsListed {
  /**
   * The provider.
   */
  providerName: ProviderId;
  /**
   * Every model the provider lists, in its own order, with its id and display name.
   */
  models: ProviderModel[];
  /**
   * Only a failed read carries a failure.
   */
  failure?: never;
}
/**
 * A provider whose catalog could not be read: why, never an empty catalog.
 */
export interface ProviderModelsFailed {
  /**
   * The provider.
   */
  providerName: ProviderId;
  /**
   * Why the read failed.
   */
  failure: ProviderReadFailure;
  /**
   * Only a read catalog carries models.
   */
  models?: never;
}
/**
 * The requested binding's catalog, or all installed providers in table order with the
 * session's own provider first where a session is named.
 */
export interface ProviderModelListResponse {
  /**
   * The groups.
   */
  providers: ProviderModelReport[];
}
/**
 * A provider whose modes were read: its modes.
 */
export interface ProviderModesListed {
  /**
   * The provider.
   */
  providerName: ProviderId;
  /**
   * Its modes.
   */
  modes: ProviderMode[];
  /**
   * Only a failed read carries a failure.
   */
  failure?: never;
}
/**
 * A provider whose modes could not be read: why, never an empty list.
 */
export interface ProviderModesFailed {
  /**
   * The provider.
   */
  providerName: ProviderId;
  /**
   * Why the read failed.
   */
  failure: ProviderReadFailure;
  /**
   * Only a read list carries modes.
   */
  modes?: never;
}
/**
 * The reply of `provider.mode.list`: one outcome per installed provider, the session's own
 * provider first, then the provider table's order.
 */
export interface ProviderModeListResponse {
  /**
   * The groups.
   */
  providers: ProviderModeReport[];
}
/**
 * The request of `provider.command.list`: the commands and skills one agent's providers
 * publish, one group per live binding the agent holds.
 */
export interface ProviderCommandListRequest {
  /**
   * The session, the scope checked first.
   */
  sessionId: SessionId;
  /**
   * The agent within it.
   */
  agentId: AgentId;
}

/** The methods of {@link PROVIDER_DRIVER_METHOD_DESCRIPTORS}, each with its kind. */
export interface ProviderDriverMethodDescriptors {
  readonly "provider.lead.read": {
    readonly method: "provider.lead.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.model.list": {
    readonly method: "provider.model.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.mode.list": {
    readonly method: "provider.mode.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.command.list": {
    readonly method: "provider.command.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link PROVIDER_DRIVER_METHOD_DESCRIPTORS}. */
export interface ProviderDriverMethodTypes {
  readonly "provider.lead.read": {
    readonly params: ProviderLeadReadRequest;
    readonly result: ProviderLeadReadResponse;
  };
  readonly "provider.model.list": {
    readonly params: ProviderModelListRequest;
    readonly result: ProviderModelListResponse;
  };
  readonly "provider.mode.list": {
    readonly params: ProviderModeListRequest;
    readonly result: ProviderModeListResponse;
  };
  readonly "provider.command.list": {
    readonly params: ProviderCommandListRequest;
    readonly result: ProviderCommandListResponse;
  };
}
/** The driver methods a client calls: their names, how each answers, and their shapes. */
export const PROVIDER_DRIVER_METHOD_DESCRIPTORS: ProviderDriverMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "provider.lead.read": /* @__PURE__ */ Object.freeze({
      method: "provider.lead.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.model.list": /* @__PURE__ */ Object.freeze({
      method: "provider.model.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.mode.list": /* @__PURE__ */ Object.freeze({
      method: "provider.mode.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.command.list": /* @__PURE__ */ Object.freeze({
      method: "provider.command.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
