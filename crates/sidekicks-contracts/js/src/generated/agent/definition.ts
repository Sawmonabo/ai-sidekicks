// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Saved agents: the definition registry, the binding that says which provider runs an agent, and the requests and refusals of the definition verbs.

import type { WireInstant } from "../internal/wire-scalars.js";
import type { SubscriptionId } from "../jsonrpc/streaming.js";
import type { WslPlace } from "../place.js";
import type { ProjectId } from "../project.js";
import type { ProviderAccountId } from "../provider/account/record.js";
import type { ProviderOptionSetting } from "../provider/declaration.js";
import type { ProviderId } from "../provider/id.js";

/** The longest reason text a refusal or a load failure carries. */
export const AGENT_REASON_MAX_LEN = 1024 as const;

/** A definition that exists but cannot produce a runnable agent now. */
export const AGENT_DEFINITION_RESOLUTION_REFUSED_CODE =
  "agent.definition.resolutionRefused" as const;

/** The agent hue wheel's twelve steps by token name, in wheel order. */
export const AGENT_ACCENT_HUES = [
  "hue00",
  "hue01",
  "hue02",
  "hue03",
  "hue04",
  "hue05",
  "hue06",
  "hue07",
  "hue08",
  "hue09",
  "hue10",
  "hue11",
] as const;

/** The `effort` value of the effort control's automatic level: the model's own default level. */
export const AUTO_EFFORT = "auto" as const;

/** A native agent file that leaves the model to its provider. */
export const INHERIT_MODEL = "inherit" as const;

/**
 * A saved definition's daemon-minted id, never its name, so a rename orphans no stored
 * reference.
 */
export type AgentDefinitionId = string & { readonly __brand: "AgentDefinitionId" };
/**
 * A live agent's daemon-minted id: the lead of a session, or an agent it reached.
 */
export type AgentId = string & { readonly __brand: "AgentId" };
/**
 * A binding as the list serves it: `providerName` where the file names a provider a registered
 * driver answers, or `unsupportedProviderName`, the name the file gave, where none does.
 */
export type AgentListedProviderBinding =
  | {
      /**
       * The provider.
       */
      providerName: ProviderId;
      /**
       * Only a provider no registered driver answers is named as the file gave it.
       */
      unsupportedProviderName?: never;
      /**
       * The model.
       */
      modelId: string;
      /**
       * The account, or `null` to follow the provider's current account.
       */
      providerAccountId: ProviderAccountId | null;
      /**
       * The effort, or `null` for the driver's default.
       */
      effort: string | null;
      /**
       * The larger window chosen, in tokens.
       */
      largerWindow?: number;
    }
  | {
      /**
       * A provider a registered driver answers is named by `providerName`.
       */
      providerName?: never;
      /**
       * The provider name the file gave.
       */
      unsupportedProviderName: string;
      /**
       * The model.
       */
      modelId: string;
      /**
       * The account, or `null` to follow the provider's current account.
       */
      providerAccountId: ProviderAccountId | null;
      /**
       * The effort, or `null` for the driver's default.
       */
      effort: string | null;
      /**
       * The larger window chosen, in tokens.
       */
      largerWindow?: number;
    };
/**
 * Where an agent's one memory lives: `user` in the daemon's own agent-memory folder, for every
 * project; `project` in the project's repository; `local` in the project but kept out of the
 * repository. Whichever provider runs the agent reads and writes the same folder.
 */
export type AgentMemoryScope = "user" | "project" | "local";
/**
 * One step of the agent hue wheel.
 */
export type AgentAccentHue =
  | "hue00"
  | "hue01"
  | "hue02"
  | "hue03"
  | "hue04"
  | "hue05"
  | "hue06"
  | "hue07"
  | "hue08"
  | "hue09"
  | "hue10"
  | "hue11";
/**
 * Whether a definition belongs to every project or to one.
 */
export type AgentDefinitionScope = "global" | "project";
/**
 * Which files a definition came from: ours, a provider's own, whose provider the entry names in
 * `originProvider`, or a plugin's, which is read-only.
 */
export type AgentDefinitionOrigin = "ours" | "provider" | "plugin";
/**
 * A watch delivers snapshots. A delivery reserves the result of exactly one call.
 */
export type AgentDefinitionSubscribeRequest =
  | {
      mode: "watch";
    }
  | {
      mode: "delivery";
    };
/**
 * One complete line of the selected result, before splitting into byte pages.
 */
export type AgentDefinitionItem =
  | {
      kind: "definition";
      /**
       * Exact saved row.
       */
      definition: AgentDefinitionListEntry;
    }
  | {
      kind: "skipped";
      /**
       * The original file name and reason.
       */
      file: SkippedImportFile;
    }
  | {
      kind: "workflowUsage";
      /**
       * The saved agent.
       */
      definitionId: AgentDefinitionId;
      /**
       * Number of workflows using it.
       */
      count: number;
    }
  | {
      kind: "lastUsedAt";
      /**
       * The saved agent.
       */
      definitionId: AgentDefinitionId;
      /**
       * Latest recorded use.
       */
      at: WireInstant;
    };
/**
 * The code of a definition that cannot resolve to a runnable agent, wherever its refusal is
 * carried: always `agent.definition.resolutionRefused`.
 */
export type AgentDefinitionResolutionRefusedCode = "agent.definition.resolutionRefused";
/**
 * Why a definition that exists cannot produce a runnable agent now. The remedy is the same
 * in every case, edit the definition or repair the account, so one code carries a reason.
 */
export type AgentDefinitionResolutionRefusedDetails =
  | {
      reason: "modelUnavailable";
      /**
       * The definition.
       */
      definitionId: AgentDefinitionId;
      /**
       * The provider.
       */
      providerName: ProviderId;
      /**
       * The model, or `null` for none bound.
       */
      modelId: string | null;
    }
  | {
      reason: "accountUnavailable";
      /**
       * The definition.
       */
      definitionId: AgentDefinitionId;
      /**
       * The account.
       */
      providerAccountId: ProviderAccountId;
    }
  | {
      reason: "allowlistUnrealizable";
      /**
       * The definition.
       */
      definitionId: AgentDefinitionId;
      /**
       * The missing tools, at least one.
       *
       * @minItems 1
       */
      toolNames: [string, ...string[]];
      /**
       * The driver's tools.
       */
      supportedToolNames: string[];
    }
  | {
      reason: "providerUnsupported";
      /**
       * The definition.
       */
      definitionId: AgentDefinitionId;
      /**
       * The provider as the definition's file names it, which may be no provider id.
       */
      unsupportedProviderName: string;
    };
/**
 * Why an edit or deletion of a saved definition was refused.
 */
export type AgentDefinitionUpdateRefusedReason = "pluginReadOnly" | "notOrphaned" | "sourceChanged";

/**
 * A running agent's provider, model, account, effort, speed and session options.
 */
export interface AgentProviderBinding {
  /**
   * The provider.
   */
  providerName: ProviderId;
  /**
   * The model.
   */
  modelId: string;
  /**
   * The account, or `null` to follow the provider's current account, resolved at run
   * start; not a foreign key, so a removed account refuses resolution rather than
   * rewriting this.
   */
  providerAccountId: ProviderAccountId | null;
  /**
   * The requested effort, or `null` to leave the choice to the provider.
   */
  effort: string | null;
  /**
   * The output speed, where one was picked; a saved definition leaves it absent.
   */
  outputSpeed?: string;
  /**
   * The values of the session options the driver declares, where any was set; an option
   * left out keeps the provider's own value, and a saved definition leaves it absent.
   *
   * @minItems 1
   */
  options?: [ProviderOptionSetting, ...ProviderOptionSetting[]];
  /**
   * The larger window chosen, in tokens, recorded when picked and sent on every resume
   * and turn; absent is the model's default window.
   */
  largerWindow?: number;
}
/**
 * A run can change individual settings on a saved binding. Omission keeps a saved choice
 * and an explicit null clears it so the provider can apply its current default.
 */
export interface AgentBindingOverrides {
  /**
   * Select this provider's binding in place of the definition's default.
   */
  providerName?: string;
  /**
   * Required for a provider the definition has no binding for.
   */
  modelId?: string;
  /**
   * The paying account, or null to follow the current account.
   */
  providerAccountId?: ProviderAccountId | null;
  /**
   * The requested effort, or null for the provider's default.
   */
  effort?: string | null;
  /**
   * The larger window in tokens, or null for the model's default.
   */
  largerWindow?: number | null;
  /**
   * The speed, or null for the provider's default.
   */
  outputSpeed?: string | null;
  /**
   * The provider's session options, or null to leave them unset.
   *
   * @minItems 1
   */
  options?: [ProviderOptionSetting, ...ProviderOptionSetting[]] | null;
}
/**
 * A definition's bindings: the one used when a caller names no driver, and one per further
 * provider. The default is one the resolver may pick, never a fallback the others patch.
 */
export interface AgentDefinitionBindings {
  /**
   * The default binding.
   */
  default: {
    /**
     * The provider.
     */
    providerName: ProviderId;
    /**
     * Only a provider no registered driver answers is named as the file gave it.
     */
    unsupportedProviderName?: never;
    /**
     * The model.
     */
    modelId: string;
    /**
     * The account, or `null` to follow the provider's current account.
     */
    providerAccountId: ProviderAccountId | null;
    /**
     * The effort, or `null` for the driver's default.
     */
    effort: string | null;
    /**
     * The larger window chosen, in tokens.
     */
    largerWindow?: number;
  };
  /**
   * One binding per further provider.
   *
   * Items: A listed binding naming a provider a registered driver answers.
   */
  overrides: {
    /**
     * The provider.
     */
    providerName: ProviderId;
    /**
     * Only a provider no registered driver answers is named as the file gave it.
     */
    unsupportedProviderName?: never;
    /**
     * The model.
     */
    modelId: string;
    /**
     * The account, or `null` to follow the provider's current account.
     */
    providerAccountId: ProviderAccountId | null;
    /**
     * The effort, or `null` for the driver's default.
     */
    effort: string | null;
    /**
     * The larger window chosen, in tokens.
     */
    largerWindow?: number;
  }[];
}
/**
 * A write's bindings: `overrides` may be left out, and is stored as an empty list.
 */
export interface AgentDefinitionBindingsDraft {
  /**
   * The default binding.
   */
  default: AgentListedProviderBinding;
  /**
   * One binding per further provider.
   */
  overrides?: AgentListedProviderBinding[];
}
/**
 * A definition's bindings as the list serves them, each provider bound once.
 */
export interface AgentListedBindings {
  /**
   * The default binding.
   */
  default: AgentListedProviderBinding;
  /**
   * One binding per further provider.
   */
  overrides: AgentListedProviderBinding[];
}
/**
 * One matcher's handlers under a hook event, in the canonical hook form each driver translates
 * into its provider's own.
 */
export interface AgentHookGroup {
  /**
   * Which calls the handlers run on; absent runs them on every call.
   */
  matcher?: string;
  /**
   * The handlers, each in the canonical handler form; the daemon checks each when it saves.
   *
   * @minItems 1
   */
  hooks: [
    {
      [k: string]: unknown | undefined;
    },
    ...{
      [k: string]: unknown | undefined;
    }[],
  ];
}
/**
 * An agent's own hooks in the canonical hook form each driver translates: per event name, the matcher groups.
 */
export interface AgentHooks {
  [k: string]: AgentHookGroup[] | undefined;
}
/**
 * One provider's failure to load a definition's file or a skill's folder.
 */
export interface ProviderLoadError {
  /**
   * The provider whose load fails.
   */
  provider: ProviderId;
  /**
   * Why it fails.
   */
  reason: string;
  /**
   * The saved agent has only repair data. No binding can run from this source.
   */
  sourceUnavailable?: true;
}
/**
 * One saved definition, as our own agent files hold it.
 */
export interface AgentDefinition {
  /**
   * The definition's id.
   */
  definitionId: AgentDefinitionId;
  /**
   * The name.
   */
  name: string;
  /**
   * The description.
   */
  description: string;
  /**
   * A glyph key from the app's icon set; `null` is the generic agent mark.
   */
  icon: string | null;
  /**
   * One step of the hue wheel; `null` is no chosen hue.
   */
  accentHue: AgentAccentHue | null;
  /**
   * The bindings.
   */
  bindings: AgentDefinitionBindings;
  /**
   * The instructions.
   */
  instructions: string;
  /**
   * The goal, or `null` for none.
   */
  goal: string | null;
  /**
   * `null` is the driver's defaults, `[]` no tools, and a list exactly those, so "I did
   * not choose" never reads as "I chose nothing".
   */
  toolAllowlist: string[] | null;
  /**
   * The turns before the agent is stopped, or `null` for no cap.
   */
  turnCap: number | null;
  /**
   * The agent's own hooks, or `null` for none.
   */
  hooks: {
    [k: string]: AgentHookGroup[] | undefined;
  } | null;
  /**
   * Where its memory lives, or `null` for no memory.
   */
  memoryScope: AgentMemoryScope | null;
  /**
   * When it was created.
   */
  createdAt: WireInstant;
  /**
   * When it last changed.
   */
  updatedAt: WireInstant;
}
/**
 * A binding's exact identifier in the calling provider's session.
 */
export interface AgentDefinitionCallForm {
  /**
   * The configured provider that runs this binding.
   */
  targetProvider: ProviderId;
  /**
   * Name reported by an active child.
   */
  identifier: string;
  /**
   * Name with the driver's mention prefix.
   */
  text: string;
}
/**
 * A project where a global agent or skill has a different provider switch from its account.
 */
export interface ProjectProviderVisibility {
  /**
   * The project whose settings differ.
   */
  projectId: ProjectId;
  /**
   * The provider reporting the switch.
   */
  provider: ProviderId;
  /**
   * Whether the provider switches the entry off in this project.
   */
  disabled: boolean;
}
/**
 * One definition as the list serves it: the record, where it lives, and its provider facts,
 * none excluding another, since an orphaned record can also carry a load error.
 */
export interface AgentDefinitionListEntry {
  /**
   * The definition's id.
   */
  definitionId: AgentDefinitionId;
  /**
   * The name.
   */
  name: string;
  /**
   * The description.
   */
  description: string;
  /**
   * A glyph key from the app's icon set; `null` is the generic agent mark.
   */
  icon: string | null;
  /**
   * One step of the hue wheel; `null` is no chosen hue.
   */
  accentHue: AgentAccentHue | null;
  /**
   * The bindings.
   */
  bindings: AgentListedBindings;
  /**
   * The instructions.
   */
  instructions: string;
  /**
   * The goal, or `null` for none.
   */
  goal: string | null;
  /**
   * `null` is the driver's defaults, `[]` no tools, and a list exactly those, so "I did
   * not choose" never reads as "I chose nothing".
   */
  toolAllowlist: string[] | null;
  /**
   * The turns before the agent is stopped, or `null` for no cap.
   */
  turnCap: number | null;
  /**
   * The agent's own hooks, or `null` for none.
   */
  hooks: {
    [k: string]: AgentHookGroup[] | undefined;
  } | null;
  /**
   * Where its memory lives, or `null` for no memory.
   */
  memoryScope: AgentMemoryScope | null;
  /**
   * When it was created.
   */
  createdAt: WireInstant;
  /**
   * When it last changed.
   */
  updatedAt: WireInstant;
  /**
   * Invocation spellings by caller, with one form per supported target binding.
   */
  callForms: {
    [k: string]: AgentDefinitionCallForm[] | undefined;
  };
  /**
   * The suggested name for an editable copy, on live library rows only.
   */
  copyName?: string;
  /**
   * The provider supplying native model defaults and tool rules, including in copies.
   */
  nativeProvider?: ProviderId;
  /**
   * Which files it came from.
   */
  origin: AgentDefinitionOrigin;
  /**
   * The provider whose own agent files hold it, exactly when `origin` is `provider`.
   */
  originProvider?: ProviderId;
  /**
   * The plugin, exactly on a plugin's agent.
   */
  pluginName?: string;
  /**
   * Every project or one.
   */
  scope: AgentDefinitionScope;
  /**
   * The project, exactly when `scope` is `project`.
   */
  projectId?: ProjectId;
  /**
   * The record's file, or for an orphaned record the last path it was known at; shown,
   * never a capability.
   */
  sourcePath: string;
  /**
   * The WSL 2 distribution the file is in, its path in Linux form; absent elsewhere.
   */
  place?: WslPlace;
  /**
   * The memory folder left in place on deletion, when its location is known.
   */
  memoryPath?: string;
  /**
   * A provider's file was renamed or deleted outside the app; the record keeps its extras
   * until it is reattached or discarded.
   */
  orphaned: boolean;
  /**
   * The provider's own configuration switches the agent off.
   */
  disabledInProvider: boolean;
  /**
   * Project exceptions to the global file's account setting, in project order.
   */
  projectVisibility?: ProjectProviderVisibility[];
  /**
   * Each provider whose load of the file fails, with the reason; empty when every provider
   * loads it.
   */
  loadErrors: ProviderLoadError[];
}
/**
 * Provider file restrictions for an independent conversation, including an explicit
 * empty tool list. A native rule is never a grant to an application tool or server.
 */
export interface AgentNativeAccess {
  /**
   * The provider that interprets these rules.
   */
  providerName: ProviderId;
  /**
   * Tools the provider must exclude, including scoped rules.
   */
  disallowedTools?: string[];
  /**
   * The provider's own limit on agentic turns, separate from an application limit.
   */
  maxTurns?: number;
}
/**
 * The provider role selected for a conversation. Inline server credentials are
 * only read at launch, from the exact registered file this role came from.
 */
export interface AgentNativeRole {
  /**
   * Provider-facing name, including any plugin namespace.
   */
  name: string;
  /**
   * The description at selection.
   */
  description: string;
  /**
   * Skills preloaded for this role.
   */
  skills?: string[];
  /**
   * The provider's observer selection.
   */
  observer?: string;
  /**
   * Instructions sent to the observers.
   */
  observerMessage?: string;
  /**
   * The provider's critical system reminder.
   */
  criticalReminder?: string;
  /**
   * Named server references without commands or credentials.
   */
  servers?: string[];
  /**
   * Verified source revision required to load private declarations.
   */
  inlineRevision?: string;
  /**
   * The role's own first turn, only when chosen to lead a new session.
   */
  initialPrompt?: string;
}
/**
 * What a running agent was started with, echoed on whichever reply started it: a record of the
 * start with the resolved binding, never a live view of the definition, which may have moved.
 */
export interface AgentResolvedConfiguration {
  /**
   * Absent for a general-purpose subagent with a delegated tool restriction.
   */
  resolvedFromDefinitionId?: AgentDefinitionId;
  /**
   * The binding it resolved to.
   */
  resolvedBinding: AgentProviderBinding;
  /**
   * The definition's chosen hue, which the agent wears for the session's life.
   */
  accentHue: AgentAccentHue | null;
  /**
   * The tool allowlist as applied.
   */
  toolAllowlist: string[] | null;
  /**
   * Native-file tool semantics and restrictions for the original provider.
   */
  nativeAccess?: AgentNativeAccess;
  /**
   * The captured native role, active only on its original provider.
   */
  nativeRole?: AgentNativeRole;
  /**
   * The hooks in effect at start.
   */
  hooks: {
    [k: string]: AgentHookGroup[] | undefined;
  } | null;
  /**
   * The memory scope in effect at start.
   */
  memoryScope: AgentMemoryScope | null;
  /**
   * The packed name whose notes follow this agent across providers and restarts.
   */
  memoryName: string | null;
  /**
   * The agent's own turn limit.
   */
  turnCap: number | null;
  /**
   * The instructions as applied.
   */
  instructions: string;
  /**
   * The goal as applied.
   */
  goal: string | null;
}
/**
 * Select the acknowledged one-shot subscription that will own this list.
 */
export interface AgentDefinitionListRequest {
  /**
   * The reservation on the calling connection.
   */
  subscriptionId: SubscriptionId;
}
/**
 * Reserve delivery before applying the enclosed request.
 */
export interface AgentDefinitionCreateCall {
  /**
   * The one-shot subscription on the calling connection.
   */
  subscriptionId: SubscriptionId;
  /**
   * The complete logical input.
   */
  request: AgentDefinitionCreateRequest;
}
/**
 * Reserve delivery before applying the enclosed request.
 */
export interface AgentDefinitionUpdateCall {
  /**
   * The one-shot subscription on the calling connection.
   */
  subscriptionId: SubscriptionId;
  /**
   * The complete logical input.
   */
  request: AgentDefinitionUpdateRequest;
}
/**
 * Reserve delivery before applying the enclosed request.
 */
export interface AgentDefinitionImportCall {
  /**
   * The one-shot subscription on the calling connection.
   */
  subscriptionId: SubscriptionId;
  /**
   * The complete logical input.
   */
  request: AgentDefinitionImportRequest;
}
/**
 * A frozen result, including the availability of each independent usage reading.
 */
export interface AgentDefinitionReceipt {
  /**
   * The subscription that owns this result.
   */
  subscriptionId: SubscriptionId;
  /**
   * A zero-based revision within this subscription.
   */
  sequence: number;
  /**
   * Number of newline-terminated records. Zero requires no page calls.
   */
  itemCount: number;
  /**
   * A successful workflow count can contain no records.
   */
  workflowUsage: boolean;
  /**
   * A successful run-history reading can contain no records.
   */
  lastUsedAt: boolean;
}
/**
 * The next contiguous span. A consumed or foreign position cannot select a result.
 */
export interface AgentDefinitionPageRequest {
  /**
   * The live subscription on this connection.
   */
  subscriptionId: SubscriptionId;
  /**
   * The receipt's revision.
   */
  sequence: number;
  /**
   * Number of bytes already consumed for this result.
   */
  offset: number;
}
/**
 * A bounded piece of the UTF-8 JSON lines encoded from [`AgentDefinitionItem`].
 */
export interface AgentDefinitionPageResponse {
  /**
   * The next bytes in order, with LF after every item including the last.
   */
  data: Uint8Array;
  /**
   * Whether another page remains in this revision.
   */
  more: boolean;
}
/**
 * The whole registry and two readings folded per reply and never stored. Each reading is absent
 * as a whole only when its source could not be read, so a card leaves its line out rather than
 * showing zero; a definition never run has no `lastUsedAt` key.
 */
export interface AgentDefinitionListResponse {
  /**
   * The definitions.
   */
  definitions: AgentDefinitionListEntry[];
  /**
   * How many workflow definitions bind each definition.
   */
  workflowUsage?: {
    [k: string]: number | undefined;
  };
  /**
   * When a session run or a workflow run last resolved each definition.
   */
  lastUsedAt?: {
    [k: string]: WireInstant | undefined;
  };
}
/**
 * A new definition. An omitted setting keeps its null state unless copied from a native
 * definition. The scope defaults to global and a project scope names its project.
 */
export interface AgentDefinitionCreateRequest {
  /**
   * The name.
   */
  name: string;
  /**
   * Copy provider-specific options from this revision, retaining its selector grammar
   * and exclusions. Omitting the tool list also keeps that revision's selectors.
   */
  copyNativeFrom?: AgentDefinitionSelection;
  /**
   * The bindings.
   */
  bindings: AgentDefinitionBindingsDraft;
  /**
   * Every project or one; absent is every project.
   */
  scope?: AgentDefinitionScope;
  /**
   * The project, exactly when `scope` is `project`.
   */
  projectId?: ProjectId;
  /**
   * The description.
   */
  description?: string;
  /**
   * A glyph key, or `null` for the generic agent mark.
   */
  icon?: string | null;
  /**
   * A hue, or `null` for none.
   */
  accentHue?: AgentAccentHue | null;
  /**
   * The instructions.
   */
  instructions?: string;
  /**
   * The goal, or `null` for none.
   */
  goal?: string | null;
  /**
   * The tools, or `null` for the driver's defaults.
   */
  toolAllowlist?: string[] | null;
  /**
   * The turn cap, or `null` for none.
   */
  turnCap?: number | null;
  /**
   * The hooks, replacing the stored ones whole, or `null` for none.
   */
  hooks?: {
    [k: string]: AgentHookGroup[] | undefined;
  } | null;
  /**
   * Where its memory lives, or `null` for no memory.
   */
  memoryScope?: AgentMemoryScope | null;
}
/**
 * The created definition, as the list serves it.
 */
export interface AgentDefinitionCreateResponse {
  /**
   * The definition.
   */
  definition: AgentDefinitionListEntry;
}
/**
 * A partial patch against the selected version, source and file state. An absent
 * patch field is unchanged and `null` clears it to the inherit state.
 * `bindings` and `hooks` replace the stored value whole. `reattachFilePath` reattaches an
 * orphaned record to a provider's file, the path main's relay put in place of the chooser's
 * token.
 */
export interface AgentDefinitionUpdateRequest {
  /**
   * The definition.
   */
  definitionId: AgentDefinitionId;
  /**
   * The update time on the selected row.
   */
  expectedUpdatedAt: WireInstant;
  /**
   * Whether the selected row was a record without a file.
   */
  expectedOrphaned: boolean;
  /**
   * Compare with the recorded path only. The registry selects the actual file.
   */
  expectedSourcePath: string;
  /**
   * The name.
   */
  name?: string;
  /**
   * The bindings, replacing the stored ones whole.
   */
  bindings?: AgentDefinitionBindingsDraft;
  /**
   * The provider's file an orphaned record is reattached to, the path main's relay put in
   * place of the chooser's token.
   */
  reattachFilePath?: string;
  /**
   * The description.
   */
  description?: string;
  /**
   * A glyph key, or `null` for the generic agent mark.
   */
  icon?: string | null;
  /**
   * A hue, or `null` for none.
   */
  accentHue?: AgentAccentHue | null;
  /**
   * The instructions.
   */
  instructions?: string;
  /**
   * The goal, or `null` for none.
   */
  goal?: string | null;
  /**
   * The tools, or `null` for the driver's defaults.
   */
  toolAllowlist?: string[] | null;
  /**
   * The turn cap, or `null` for none.
   */
  turnCap?: number | null;
  /**
   * The hooks, replacing the stored ones whole, or `null` for none.
   */
  hooks?: {
    [k: string]: AgentHookGroup[] | undefined;
  } | null;
  /**
   * Where its memory lives, or `null` for no memory.
   */
  memoryScope?: AgentMemoryScope | null;
}
/**
 * The whole row after the update, so a client never merges its own patch.
 */
export interface AgentDefinitionUpdateResponse {
  /**
   * The definition.
   */
  definition: AgentDefinitionListEntry;
}
/**
 * The exact definition revision selected for a copy, edit or deletion.
 */
export interface AgentDefinitionSelection {
  /**
   * The definition.
   */
  definitionId: AgentDefinitionId;
  /**
   * The update time on the selected row.
   */
  expectedUpdatedAt: WireInstant;
  /**
   * Whether the selected row was a record without a file.
   */
  expectedOrphaned: boolean;
  /**
   * Compare with the recorded path only. The registry selects the actual file.
   */
  expectedSourcePath: string;
}
/**
 * A delete's answer.
 */
export interface AgentDefinitionDeleteResponse {
  /**
   * Always `true`.
   */
  deleted: true;
}
/**
 * Writes the chosen definitions into the folder the person picked, one Markdown file each, every
 * binding with its account left out. An unknown or orphaned id refuses the whole export.
 */
export interface AgentDefinitionExportRequest {
  /**
   * The definitions, at least one.
   *
   * @minItems 1
   */
  definitionIds: [AgentDefinitionId, ...AgentDefinitionId[]];
  /**
   * The folder, the path main's relay put in place of the chooser's token.
   */
  folder: string;
}
/**
 * How many definition files the export wrote.
 */
export interface AgentDefinitionExportResponse {
  /**
   * The count.
   */
  exportedCount: number;
}
/**
 * Reads the folder the person picked and creates every agent definition in it in one
 * transaction: it only creates, suffixes a colliding name, lands each in the global scope with
 * no account, and lists every other file it skipped.
 */
export interface AgentDefinitionImportRequest {
  /**
   * The folder, the path main's relay put in place of the chooser's token.
   */
  folder: string;
}
/**
 * A file an import skipped.
 */
export interface SkippedImportFile {
  /**
   * The file's name.
   */
  fileName: string;
  /**
   * Why it was skipped.
   */
  reason: "notAnAgentDefinition";
}
/**
 * The created rows under their final names, and each skipped file, listed once.
 */
export interface AgentDefinitionImportResponse {
  /**
   * The created definitions.
   */
  definitions: AgentDefinitionListEntry[];
  /**
   * The skipped files.
   */
  skipped: SkippedImportFile[];
}
/**
 * The operating system's own cause of a failed export write, as it reported it.
 */
export interface AgentDefinitionExportWriteFailedDetails {
  /**
   * The cause.
   */
  cause: string;
}
/**
 * The update refusal's details: the definition and why.
 */
export interface AgentDefinitionUpdateRefusedDetails {
  /**
   * The definition.
   */
  definitionId: AgentDefinitionId;
  /**
   * Why.
   */
  reason: AgentDefinitionUpdateRefusedReason;
}

export {
  validateAgentAccentHue,
  validateAgentDefinitionCallForm,
  validateAgentDefinitionId,
  validateAgentHookGroup,
  validateAgentId,
  validateAgentMemoryScope,
  validateAgentNativeAccess,
  validateAgentNativeRole,
  validateAgentProviderBinding,
  validateAgentResolvedConfiguration,
} from "../checks/agent/definition.js";
