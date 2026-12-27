# Agent Definition Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-024 — Agent Definitions And Peer Invocation

Governed by [Spec-026](../../specs/026-agent-definitions-and-peer-invocation.md) and, for plugins, [Spec-029](../../specs/029-skills.md). The library uses `agent.definition.list`, `agent.definition.create`, `agent.definition.update`, `agent.definition.delete`, `agent.definition.export` and `agent.definition.import`. The editor reads the tool catalog through `agent.callbackTool.list`. The definition verbs carry no `sessionId`. A peer-invocation call is an ordinary tool call on the bridge, so it rides the existing `toolExecution` approval category through the approval pipeline at the session's own permission level. No `ApprovalCategory` value is added. Refusals: [error-contracts.md §Agent Definitions](./error-contracts.md#agent-definitions). **No event type is minted**: definition mutation is machine-local configuration rather than session history, and every session-visible consequence of a peer invocation is already carried by the existing tool-activity and run-lifecycle events. A definition reaches the person's linked devices like every other screen, and otherwise leaves the machine only in the export files the person writes, with every binding's account left out.

### Delivering saved definitions

`agent.definition.subscribe` acknowledges a subscription on the current connection. The desktop helper also checks the original window port. Closing the subscription releases its selected result. A caller chooses one mode.

- `watch` sends a receipt for the initial registry and another for the latest revision after changes. The reader drains one complete snapshot at a time. A streamed revision supersedes the pending list read. Reopening takes a fresh snapshot.
- `delivery` holds the result of one call. List takes `{ subscriptionId }`. Create, update and import take `{ subscriptionId, request }`, where `request` is the logical input below. Each call claims its subscription before doing work. The control reply is a receipt for the exact selected or committed result. Losing that reply never authorizes replay of a write. If the caller receives the write receipt but loses a later page, it reports the completed operation and the missing details separately. Delete and export return their small replies directly.

For a nonempty receipt, call `agent.definition.page` with its subscription ID and sequence. Begin at byte offset zero and advance by the received attachment length while `more` is true. The server accepts each position once. A stale, reused or foreign selection fails with `agent.definition.unreadable`. Each attachment contains at most `PAGE_MAX_BYTES` bytes. It can end within a UTF-8 character or JSON record. Each record ends with LF. Apply the logical response only when all records have arrived in order and their count matches the receipt. An available usage reading with no records is an empty object. An unavailable reading is omitted.

```ts
type AgentDefinitionSubscribeRequest = { mode: "watch" } | { mode: "delivery" };
interface AgentDefinitionReceipt {
  subscriptionId: SubscriptionId;
  sequence: number;
  itemCount: number;
  workflowUsage: boolean;
  lastUsedAt: boolean;
}
interface AgentDefinitionPageRequest {
  subscriptionId: SubscriptionId;
  sequence: number;
  offset: number;
}
interface AgentDefinitionPageResponse {
  data: Uint8Array;
  more: boolean;
}
type AgentDefinitionItem =
  | { kind: "definition"; definition: AgentDefinitionListEntry }
  | { kind: "skipped"; file: AgentDefinitionImportResponse["skipped"][number] }
  | { kind: "workflowUsage"; definitionId: AgentDefinitionId; count: number }
  | { kind: "lastUsedAt"; definitionId: AgentDefinitionId; at: string };
```

### Logical inputs and results

```ts
// A daemon-minted opaque immutable identifier. NEVER the definition's name: the name is a mutable
// human label, and a rename must not orphan an audit row or a stored reference. Same discipline as
// ProviderAccountId (Plan-023) — the identity and the words a person reads are separate axes on purpose.
type AgentDefinitionId = string & { readonly __brand: "AgentDefinitionId" };

// One step of the console's twelve-step hue wheel, by its token name: the closed set
// `AGENT_ACCENT_HUES`, declared once and refused off the wheel.
type AgentAccentHue =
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

// A saved, machine-local agent configuration. Configuration, not session state: not events-canonical,
// not rebuilt from the event log. Every axis below is one a run already carries, so this
// shape composes existing axes into a reusable named bundle and mints no new configuration dimension.
// One provider binding: which provider runs the agent, on which model, paying from which account, at
// which reasoning effort, and — on a running agent — at which output speed and session options. A
// definition carries a DEFAULT binding and any number of overrides, so one saved agent runs on every provider it binds
// without a second definition — the cross-provider bridge the library is for. The default is one of
// the bindings rather than a fallback beside them. On a running agent,
// `agent.config.update` moves the binding's members, and the binding events
// (orchestration-payloads.md §Plan-013) carry it from and to.
// A binding names a provider a registered driver answers. Only the definition list serves a binding
// whose file names a provider no registered driver answers, and it serves it as its own arm: no
// `providerName`, and `unsupportedProviderName` holding the name as the file gave it, so a binding's
// provider is only ever one the app runs.
interface AgentProviderBinding {
  // provider driver key, an open ProviderId checked against the registered drivers, matching the
  // agent surface's driver axis; on a live agent's binding it is checked where
  // agent.providerBinding.changed writes it
  providerName: ProviderId;
  modelId: string;
  providerAccountId: ProviderAccountId | null; // null = follow the provider's current account — the one marked `Default`, which `provider.account.current.update` moves — resolved AT THE MOMENT THE RUN STARTS and followed when the mark moves. Deliberately not a foreign key: a definition may name an account that is later removed, and that must surface as a typed resolution refusal the person can act on, not as a delete-time cascade that silently rewrites the definition
  // Pass a saved level through unchanged. The provider reports the level it applies.
  effort: string | null; // null leaves the choice to the driver
  outputSpeed?: string; // set on a running agent's binding through agent.config.update; a saved definition's bindings leave it absent, because the editor authors no speed
  // The values of the session options the binding's driver declares, at most one per option id; an
  // option left out keeps the provider's own value. Set on a running agent's binding through
  // agent.config.update; a saved definition's bindings leave it absent.
  options?: ProviderOptionSetting[];
  // The larger window chosen, in tokens, recorded when it was picked: the `contextWindow` of the
  // larger row picked (`ProviderModel.largerWindow`). Absent means the model's default window. A
  // figure is recorded only for a larger row that shares its default row's id (Codex); a Claude
  // larger row is chosen by its own id, which carries Claude Code's `[1m]` mark. Every resume
  // and fork sends the recorded figure. The editor saves the selected model and window together.
  largerWindow?: number;
}

// A session lead, a dispatched agent or a workflow step can override just the settings it needs.
// Omitted settings come from the selected provider's binding. Null clears a saved choice.
interface AgentBindingOverrides {
  providerName?: string;
  modelId?: string; // required when the definition has no binding for this provider
  providerAccountId?: ProviderAccountId | null;
  effort?: string | null;
  largerWindow?: number | null;
  outputSpeed?: string | null;
  options?: ProviderOptionSetting[] | null;
}

// Saved bindings reject run-only controls. An edit preserves an unsupported
// provider until the person replaces it.
type SupportedListedBinding = Omit<AgentProviderBinding, "outputSpeed" | "options">;
type AgentListedProviderBinding =
  | SupportedListedBinding
  | (Omit<SupportedListedBinding, "providerName"> & { unsupportedProviderName: string });

// A session option a provider's driver declares on its section of provider.list
// (`sessionOptions`), drawn by its kind where its placement says, and shown on a session only where
// the provider reports it available there. No option is per provider in the contract: today Claude
// Code's driver declares one, Ultracode, a switch in the effort menu.
interface ProviderSessionOption {
  id: string; // a lowercase letter, then up to 63 letters or digits; unique within its provider
  label: string;
  placement: "effortMenu"; // in the effort menu, under its levels
  control: { control: "switch" } | { control: "choice"; options: ProviderChoiceOption[] };
}
interface ProviderChoiceOption {
  value: string;
  label: string;
  line?: string;
  unavailableReason?: string; // the provider's reason it cannot be picked; absent while it can
}
// One session option's value as an agent's binding sets it: on or off for a switch, an option's
// value for a choice.
interface ProviderOptionSetting {
  id: string;
  value: boolean | string;
}

interface AgentDefinition {
  definitionId: AgentDefinitionId;
  name: string; // mutable label; unique per origin and scope under full Unicode case folding, arbitrated by the unique
  // index over the stored `name_folded` key (I-024-7), so a provider's own `reviewer` sits beside ours; the
  // service pre-check is a legibility affordance
  description: string; // may be empty; written by the person
  // A glyph key from the console's own icon set. Icon and color are separate fields rather than one theme,
  // so a person can change either without the other. null = the generic agent mark.
  icon: string | null;
  // The chosen hue. null = no chosen hue, and the card draws the generic mark's own.
  accentHue: AgentAccentHue | null;
  // The provider bindings. `overrides` is present on a stored row and may be empty, so a reader never has
  // to tell an empty set from a missing one.
  bindings: {
    default: SupportedListedBinding;
    overrides: SupportedListedBinding[];
  };
  instructions: string; // may be empty; system-prompt content the person writes
  goal: string | null;
  toolAllowlist: string[] | null; // null = the driver's defaults, [] = no tools at all, populated = exactly these. Collapsing null and [] would make "I did not choose" indistinguishable from "I chose nothing"
  // Application turn limit. The daemon counts rounds and denies further calls at the
  // cap, keeping the report and marking a step-limit interruption. Claude Code enforces
  // its own `maxTurns` instead when that limit is lower or equal, or no app cap was set.
  // Budgets are separate. See [Spec-014 §Budget Policies](../../specs/014-multi-agent-orchestration.md#budget-policies).
  turnCap: number | null;
  // The agent's own hooks, on every origin and every provider, in Claude Code's own shape — the form an
  // agent file's `hooks` key holds, one entry per event, each a list of `{ matcher?, hooks: [handler] }`.
  // null = none. The console's own pause hooks are the daemon's and never appear here.
  hooks: AgentHooks | null;
  // The agent's one memory, read on screen as `All projects`, `This project · in the repo`,
  // `This project · not in the repo` or `None`: "user" = every project, in the daemon's own
  // agent-memory folder, which every Claude Code config home links to; "project" = this project, kept
  // in the repository; "local" = this project, kept outside the repository; null = none. Claude Code
  // reads it natively and the daemon reads it for a Codex run, so whichever provider runs the agent
  // reads and writes the same folder.
  memoryScope: "user" | "project" | "local" | null;
  createdAt: string; // ISO-8601
  updatedAt: string;
}

// Claude Code's own hook value, keyed by event name. Each handler is carried as that provider's hook
// schema spells it and validated against it at save; the editor draws one row per handler.
type AgentHooks = Record<
  string,
  Array<{ matcher?: string; hooks: Array<Record<string, unknown>> }>
>;

// The RESOLVED-CONFIGURATION ECHO: every field as actually applied, once a run has started under a
// definition. It rides the response of whichever request started that run — the scratch session a
// try-it starts, the workflow step's own record, and the agent row a name in a composer produces —
// so a resolved binding has exactly ONE home on the wire and no surface reconstructs it by merging
// its own request with a registry row that may already have moved. `instructions` is part of the
// echo rather than left out of it: without it a caller cannot tell which system prompt the run
// actually received except by re-reading the registry, which is the live-view read I-024-2 forbids.
// The goal is echoed as the definition set it; the agent also starts with it as its own goal
// command, which `session.goal.updated` records. Where the definition is bound plural the echo
// carries the RESOLVED BINDING in place of the folded axes, so a reader is told which side of the
// per-field merge won rather than which axes existed to merge. The hue is echoed so every client
// tints the agent with the step its definition chose, read off the event that brought the agent in
// rather than off a registry row that may since have moved.
type AgentResolvedConfiguration = {
  resolvedFromDefinitionId: AgentDefinitionId;
  resolvedBinding: AgentProviderBinding;
  memoryName: string | null;
  nativeAccess?: {
    providerName: ProviderId;
    disallowedTools?: string[];
    maxTurns?: number;
  };
  // Original role for its own provider. Private inline server settings stay in the selected file.
  nativeRole?: {
    name: string;
    description: string;
    skills?: string[];
    observer?: string;
    observerMessage?: string;
    criticalReminder?: string;
    servers?: string[];
    inlineRevision?: string;
    initialPrompt?: string;
  };
} & Pick<
  AgentDefinition,
  "accentHue" | "toolAllowlist" | "instructions" | "goal" | "hooks" | "turnCap" | "memoryScope"
>;

// agent.definition.list — machine-local and unfiltered: every definition from its origins — ours
// (`.ai-sidekicks/agents/`, global or in a project), each installed provider's own agent files, and a
// plugin's, which is read-only — one list serving the library, the composer's Sidekicks group, a
// workflow node's chooser and every label that names an agent. The daemon parses every file itself
// rather than trusting a provider's own load. The list is frozen when selected.
// One definition as the list serves it: the record, where it lives, and two provider facts, each its
// own field and neither excluding another.
type AgentDefinitionListEntry = Omit<AgentDefinition, "bindings"> & {
  copyName?: string; // suggested editable name for a live row in a list or watch, absent on mutation receipts
  bindings: {
    default: AgentListedProviderBinding;
    overrides: AgentListedProviderBinding[];
  };
  // Each calling provider has its own spelling for each configured target.
  // Native names stay on the caller's provider. A name alone never grants a delegation.
  callForms: Record<ProviderId, { targetProvider: ProviderId; identifier: string; text: string }[]>;
  origin: "ours" | "provider" | "plugin";
  originProvider?: ProviderId; // present exactly when origin is "provider": whose own agent files hold it
  pluginName?: string; // present exactly on a plugin's agent
  scope: "global" | "project";
  projectId?: ProjectId; // present exactly when scope is "project"
  sourcePath: string; // the file the record lives in, or for an orphaned record the last path its file was known at; display-only data
  place?: WslPlace; // the WSL 2 distribution the file is in, its path in Linux form there; absent elsewhere
  memoryPath?: string; // the folder left in place when the definition is deleted
  orphaned: boolean; // a provider's file was renamed or deleted outside the app: the record keeps its extras until it is reattached or discarded
  disabledInProvider: boolean; // the provider's own configuration switches the agent off
  loadErrors: ProviderLoadError[]; // unique by provider, empty when every provider loads the file
  // A definition whose file names a provider this app doesn't run is listed too, its chip reading
  // `<name> · not supported here`. The read carries that name apart from the binding's ProviderId,
  // and starting the definition is refused with `agent.definition.resolutionRefused`, reason
  // `providerUnsupported`, until another provider is picked.
};
// A queued mention keeps the exact target and spelling offered by the caller at this revision.
type QueuedAgentPick = Pick<AgentDefinitionListEntry, "definitionId" | "updatedAt"> & {
  callerProvider: ProviderId;
  form: AgentDefinitionListEntry["callForms"][ProviderId][number];
};

// One provider's failure to load an entry, with the reason. The agent list and the skill list share
// the one type.
interface ProviderLoadError {
  provider: ProviderId;
  reason: string;
  sourceUnavailable?: true; // a failed source read or duplicate keeps repair data only and blocks every binding
}
interface AgentDefinitionListResponse {
  definitions: AgentDefinitionListEntry[];
  // How many workflow definitions bind each definition, folded per reply over the current body of
  // every workflow definition on the machine (each `agent`-typed param counted once per workflow) and
  // never stored. Optional as a whole, and absent only when the workflow store could not be read;
  // a listed definition no workflow binds maps to 0 (Spec-026 §Interfaces And Contracts).
  workflowUsage?: Record<AgentDefinitionId, number>;
  // When a session run or a workflow run last resolved each definition, folded per reply from the runs
  // that record their resolved-from definition and never stored. Optional as a whole, and absent only
  // when run history could not be read; a definition never run has no key.
  lastUsedAt?: Record<AgentDefinitionId, string>;
}

// agent.definition.create requires name and bindings. Omitted binding choices inherit defaults.
// On create and update, description, instructions and goal cannot contain NUL. Description and
// instructions may be empty. A goal must contain at least one character or be null.
// The daemon saves the file under the scope's `.ai-sidekicks/agents/` and the row in one operation.
interface AgentDefinitionCreateRequest {
  name: string;
  description?: string;
  icon?: string | null;
  accentHue?: AgentAccentHue | null;
  // `overrides` is OPTIONAL on the request and always present on the stored row — the same
  // stored-versus-draft grammar the rest of this surface uses: an author who has not added one submits
  // nothing, and the daemon stores an empty list rather than leaving the member absent.
  bindings: {
    default: AgentListedProviderBinding;
    overrides?: AgentListedProviderBinding[];
  };
  instructions?: string;
  goal?: string | null;
  toolAllowlist?: string[] | null;
  turnCap?: number | null;
  hooks?: AgentHooks | null;
  memoryScope?: AgentDefinition["memoryScope"];
  scope?: "global" | "project"; // the editor's Global or project control; omitted = "global"
  projectId?: ProjectId; // required when scope is "project"
}
interface AgentDefinitionCreateResponse {
  definition: AgentDefinitionListEntry;
}

// Every edit, reattachment and deletion uses the row originally selected from the list.
// Copy sourcePath exactly, including in WSL. It is a comparison value only.
// A changed selection is refused with agent.definition.updateRefused (sourceChanged).
interface AgentDefinitionSelection {
  definitionId: AgentDefinitionId;
  expectedUpdatedAt: string; // updatedAt as listed
  expectedOrphaned: boolean; // orphaned as listed
  expectedSourcePath: string; // sourcePath as listed
}

// agent.definition.update applies a partial patch. Absent patch fields stay unchanged.
// Explicit null clears a nullable choice. A provider file receives only fields it supports.
// Removing the provider's binding leaves its own stored model and effort in that file.
// Plugin agents are read-only.
interface AgentDefinitionUpdateRequest extends AgentDefinitionSelection {
  name?: string;
  description?: string;
  icon?: string | null;
  accentHue?: AgentAccentHue | null;
  // `bindings` patches as a WHOLE-OBJECT REPLACE, not per override: a per-override patch grammar would
  // need stable override identities and a three-way merge, which is more wire than the editor's own
  // save-the-whole-set gesture needs. Absent still leaves the stored bindings alone.
  bindings?: {
    default: AgentListedProviderBinding;
    overrides?: AgentListedProviderBinding[];
  };
  instructions?: string;
  goal?: string | null;
  toolAllowlist?: string[] | null;
  turnCap?: number | null;
  hooks?: AgentHooks | null; // a whole-object replace, as `bindings`
  memoryScope?: AgentDefinition["memoryScope"];
  // Reattach an orphaned record to a provider's file. On desktop, main resolves the
  // file chooser token into this path before the request reaches the daemon.
  reattachFilePath?: string;
}
interface AgentDefinitionUpdateResponse {
  definition: AgentDefinitionListEntry; // the full post-update row, so a client never reconstructs it by merging its own patch
}

// agent.definition.delete does not cascade. A session already running this
// agent keeps the configuration it was given, and a workflow node that references it refuses at its
// next run; the caller's own confirmation is where that consequence is named, so the wire carries no
// force flag and no dependency list (Spec-026 §State And Data Implications). On an agent that came
// from a provider's own file, the daemon checks that the path is the provider's agent file it read,
// deletes that file and the record beside it in one act, so the provider loses the agent too. On an
// orphaned record it discards the record. A changed selection is refused with
// agent.definition.updateRefused (sourceChanged), a plugin with pluginReadOnly.
// The path is a comparison against the registry, never permission to delete a file.
type AgentDefinitionDeleteRequest = AgentDefinitionSelection;
interface AgentDefinitionDeleteResponse {
  deleted: true;
}

// agent.definition.export — writes the chosen definitions into the folder the person picked with
// the platform's own dialog, one Markdown file per definition: each definition's record, icon,
// accent, hooks and memory scope, and every binding with the account left out. The notes in an
// agent's memory folder are never read into a file. The daemon leaves the accounts out itself and
// never relies on the caller to. The request carries the picked folder's token; main's relay turns
// it into the path the daemon writes, so no path string crosses the bridge (Preload Bridge
// Contract). An unknown or orphaned id refuses the whole export. A failed write refuses with
// `agent.definition.exportWriteFailed`, carrying the operating system's cause.
interface AgentDefinitionExportRequest {
  definitionIds: AgentDefinitionId[]; // one or more
  folder: FilePathRef;
}
interface AgentDefinitionExportResponse {
  exportedCount: number;
}

// agent.definition.import — reads the definition files in the folder the person picked with the
// platform's own dialog and creates every definition in them in one daemon transaction. It
// creates global definitions and never overwrites. A collision uses the same name as Duplicate,
// appending ` copy`, then ` copy 2` and so on, shortening the original by whole code points to fit.
// Names already chosen in the import count too. Each file keeps its hooks and memory scope. The
// files carry no account, so an import never binds one. Every other file in the folder is skipped and
// listed once with its reason, as Claude Code treats its own agents folder; no import is refused whole
// for a file that is not a definition.
interface AgentDefinitionImportRequest {
  folder: FilePathRef;
}
interface AgentDefinitionImportResponse {
  definitions: AgentDefinitionListEntry[]; // the created rows, under their final, possibly suffixed, names
  skipped: Array<{ fileName: string; reason: "notAnAgentDefinition" }>; // exact file name, including whitespace
}

// A watch announces a complete revision after edits, imports, file changes or plugin changes.
type AgentDefinitionSubscribeStream = AsyncIterable<AgentDefinitionReceipt>;

// agent.callbackTool.list — the daemon's callback tools, one of the allowlist picker's three
// sources beside the MCP catalog (`mcp.server.list`, mcp-governance-payloads.md §Plan-022) and each
// provider's own built-in tools (the `builtInTools` list each driver's descriptor carries on
// `provider.list`, settings-payloads.md). Machine-wide, because the editor has no session: a static
// catalog of the registrations in code — the bridge's verbs, the session tools and the workflow
// tools — whose names the daemon curates and never takes from provider output. The request is
// `EmptyPayload`.
interface AgentCallbackToolListResponse {
  tools: Array<{
    name: string; // the wire name a provider sees
    label?: string; // the words a person reads, the one label the picker and the transcript both draw; absent = the name in sentence case
    description: string;
  }>;
}

// The terminal and the browser use the same provider installation. Each managed account
// follows changes through its own provider. A plugin's agents and skills are read-only.
interface PluginSummary {
  id: string;
  provider: ProviderId;
  name: string;
  displayName: string;
  description: string;
  marketplace: string;
  installed: boolean;
  accountScoped: boolean; // true when a change applies only to the terminal's signed-in account
  hasOptions: boolean;
  loadError?: string;
}
interface PluginCatalogListRequest {
  provider: ProviderId;
  forceRefetch?: true; // a manual refresh of the first page
  query?: string;
  offset?: number;
  limit?: number;
}
interface PluginCatalogListResponse {
  plugins: Array<
    PluginSummary & {
      section: "catalog" | "workspace" | "sharedWithMe";
      carries?: { agents: number; skills: number; mcpServers: number; hooks: number };
    }
  >;
  marketplaces: Array<{ name: string; removable: boolean }>;
  total: number;
  workspaceTotal: number;
  sharedWithMeTotal: number;
  marketplaceTotal: number; // same offset and limit, counted separately from plugins
}
interface PluginRef {
  provider: ProviderId;
  id: string;
}
interface PluginItem {
  name: string;
  description: string | null;
}
// Options expose presence alone. The provider receives submitted values on stdin.
interface PluginOption {
  key: string;
  title: string;
  description: string;
  isSensitive: boolean;
  isRequired: boolean;
  isSet: boolean;
}
interface PluginReadResponse {
  items: {
    agents: PluginItem[];
    skills: PluginItem[];
    mcpServers: PluginItem[];
    hooks: PluginItem[];
  };
  source: { marketplace: string; repository?: string; commit?: string };
  options: PluginOption[];
  hasApps: boolean;
}
interface PluginOptionsResponse {
  options: PluginOption[];
}
interface PluginOptionsUpdateRequest extends PluginRef {
  values: Record<string, string>;
}
interface PluginInstallRequest extends PluginRef {
  options?: Record<string, string>;
}
interface PluginInstallResponse {
  plugin: PluginSummary;
}
interface PluginUninstallResponse {
  uninstalled: true;
}
interface PluginInstalledListRequest {
  provider?: ProviderId;
  query?: string;
  offset?: number;
  limit?: number;
  reuse?: true; // page through the last inventory when the catalog is unavailable
}
interface PluginInstalledListResponse {
  plugins: PluginSummary[];
  total: number;
}
// Only the host's native picker supplies a folder path.
interface PluginMarketplaceAddRequest {
  provider: ProviderId;
  source: { kind: "repository"; address: string } | { kind: "folder"; folderPath: string };
}
interface PluginMarketplaceRemoveRequest {
  provider: ProviderId;
  name: string;
}
interface PluginMarketplaceAddResponse {
  name: string;
}
interface PluginMarketplaceRemoveResponse {
  removed: true;
}
interface PluginAppListRequest {
  provider: ProviderId;
  pluginId: string;
  forceRefetch: boolean;
}
interface PluginAppListResponse {
  apps: Array<{
    appId: string;
    name: string;
    accounts: Array<{
      providerAccountId: ProviderAccountId;
      name: string;
      linked: boolean;
      // An unlinked account carries a provider HTTPS address or the reason it is unavailable.
      connectUrl?: string;
      unavailable?: string;
    }>;
  }>;
}

// ---- The peer-invocation bridge: one tool server, six verbs (Plan-024 T4.1) ----
// The daemon serves a session exactly ONE tool server, carrying six verbs — agent_run, agent_message,
// agent_wait, agent_stop, agent_close and agent_list, their fields snake_case because a model reads
// them — registered as ordinary SessionCallbackTool entries through the existing callback-tool
// dispatch seam (Spec-004 §Required Behavior). Every word a model reads from them — descriptions,
// fields, results and errors — is Spec-026 §Bridge Tool Texts; the shapes below are the arguments
// each verb's schema accepts and what its result carries. The host is the daemon's own, sits OUTSIDE
// the Spec-024 MCP governance model (Spec-024 §Non-Goals), and is never override-governed. Both legs
// reach the verbs on the daemon's one shared `sidekicks` tool server, through the one entry each session
// carries — Claude Code an in-process server named in `initialize`'s `sdkMcpServers`, Codex a `url`
// entry in the conversation's `mcp_servers` table at `thread/start`, never Codex `dynamicTools`. On a Codex lead the tool server itself is the interface
// — `agent_run`'s `agent` field lists every cross-provider agent by name and description, the way
// Codex lists its own roles in `spawn_agent`, because Codex is sent no server instructions — and the
// lead runs one by name. On a Claude Code lead a cross-provider agent is a session-pack entry whose
// ONLY tools are these six and whose prompt makes it a stand-in that hands the agent its task word for
// word and returns its answer word for word: the lead's own tool list never holds them, so the lead
// reaches the agent through that entry and nothing else.
// All six are registered at spawn UNCONDITIONALLY and adjudicated per invocation, exactly as every
// other daemon-registered tool is: the call rides the `toolExecution` approval category through the
// approval pipeline under the session's own permission level — an asking level raises the same
// approval card any tool call raises, an approval rule can answer it, and a level that never asks
// never asks for this either — and a decline answers `denied` rather than hiding the tool.
// State-gated registration is refused — it would make any change invisible until the
// next spawn, because `callbackTools` rides only CreateSessionParams / ResumeSessionParams and no
// live-registry mutation seam exists, so the person who changed what the session permits mid-session
// would see nothing change until the leg respawned. Per-call adjudication needs no such seam.
// One withholding is inherited rather than invented: while the daemon's approval service — the
// in-process create the callback-tool host waits on — is not running, Spec-004's fail-closed
// availability rule withholds the WHOLE callbackTools registry at spawn, and these go with it.
// A definition's `toolAllowlist` filters this registry like any other tool source (I-024-10): a run
// under a definition whose allowlist is `[]` receives NO bridge verbs, and one naming an explicit set
// receives them only if it names them — an allowlist that did not bind the daemon's own curated tools
// would report a restriction that is not in force.
// Outcomes map onto the EXISTING CallbackToolResult arms; no result arm is added and no code is minted.
// A declined approval or an admission refusal answers `denied` carrying its reason; an unknown target or
// schema-invalid arguments answers `failed`. No invocation is left unanswered.
// EVERY VERB THAT NAMES A TARGET NAMES AN AGENT. `agent_run` names an agent by the provider-carrying
// name the session pack exposes it under, which the daemon resolves to its definition at the call, or
// by a handle an earlier `agent_run` returned; `agent_message`, `agent_wait`, `agent_stop` and
// `agent_close` name an agent already running in this session, by the handle `agent_run` returned;
// `agent_list` names none. `agent_run` may also carry a model and a reasoning effort, as both
// providers' own spawn calls take them. A request naming a provider, an account or a machine is REFUSED —
// the agent's binding names them, and the unit an agent addresses is another configured agent, never a
// vendor — which is why every argument shape below refuses an unknown member and none carries a
// provider or account.
// STATE LIVES IN THE DAEMON, NEVER IN THE TOOL-SERVER PROCESS. The handles, the provider-side thread and
// process identities, and what each agent has produced are the daemon's own, which is why nothing below
// carries a provider-side identifier even though the daemon holds one. A provider restarts a tool server
// under a live session and state held in that process goes with it: measured, the restart lost the
// handles, the next wait answered that no such handle existed, and the agent's whole task was re-run
// from the start — a second billed turn nobody asked for.

// The bridge's address for one running agent, minted by the daemon when `agent_run` admits it and the
// only address the other verbs take. Opaque and session-scoped, and deliberately NOT a RunId, an
// AgentId, or any provider-side thread or process id: a caller that could name a provider object could
// reach past the daemon that owns it.
type AgentBridgeHandle = string & { readonly __brand: "AgentBridgeHandle" };

// agent_run — start an agent and ANSWER AT ONCE with its handle, never blocking until the work is
// done.
// The daemon resolves the definition, starts that provider's own unit of work under it — a thread
// on the Codex leg, a process on the Claude leg — admits the run through the ordinary orchestration
// pipeline, and links it to the run that reached it, the link recording `reachedBy: "bridgeRun"`
// (orchestration-payloads.md §Plan-013's ChildRunProvenance); this surface mints no run kind. The
// daemon shows a bridged agent under the lead that reached it and hands the lead its result.
// Admission is evaluated SYNCHRONOUSLY inside the creation call, so the verb can never answer with
// the handle of a run that then died at admission. No admission check bounds how deep the chain
// runs: an agent reached through the bridge may reach another, and that one another, to any depth.
// Because the daemon owns the started process it reads that agent's output word by word in both
// directions, unlike a provider's own in-session helper seen through its lead.
// Exactly one of `agent` and `handle` is present.
interface AgentBridgeRunArguments {
  agent?: string; // the provider-carrying name, such as `sidekicks:claude-reviewer`; resolved to its definition at the call
  handle?: AgentBridgeHandle; // gives that agent a new task in its same conversation, with its memory, instead of starting another
  message: string; // the task, self-contained
  model?: string; // this run's model in place of the binding's, resolved as the binding's is
  effort?: string; // this run's reasoning effort in place of the binding's, resolved as the binding's is
  // A JSON Schema the agent's final answer must fit, which `agent_wait` then returns as an object. On
  // Claude Code it is `--json-schema` on the agent's process, which binds every turn of that process, so
  // a later `agent_run` with a different schema or none restarts the process on `--resume` at its next
  // idle moment and the same schema keeps it; on Codex it is `outputSchema` on the conversation's
  // `turn/start`.
  output_schema?: Record<string, unknown>;
}
interface AgentBridgeRunResult {
  handle: AgentBridgeHandle;
}

// agent_message — send a running agent more words. While it works the message steers what it is doing
// at its next step; a message not taken within 10 seconds stays queued for that step and the answer
// says so. A message to one that has ALREADY FINISHED continues the same conversation with its memory
// intact rather than opening a second one, so a follow-up costs one more turn rather than a whole
// repeat; the conversation stays open until `agent_close` ends it.
interface AgentBridgeMessageArguments {
  handle: AgentBridgeHandle;
  message: string;
}

// agent_wait — BOUNDED, and it always settles. It returns within 10 seconds whatever the agent's state
// is then — still running, with what the agent has produced so far, or the terminal it reached with its
// output — which is also the longest a steer from the lead waits. While the agent's question is with the
// person it answers that the agent is waiting for the person's answer, so the caller reads the wait as
// the person's and not a stall. A steer or stop the person made from the agent's row is reported on the
// next wait, for the caller to relay. A blocking wait would make the agent
// unsteerable by construction — on the Claude leg a helper reads what it is sent only at a tool round,
// so each bounded wait is the round that lets a steer land. A Claude Code agent's run counts as
// finished only when its process has no turn running and no background task left, because a Claude
// Code turn can end while a helper it started still runs.
// A wait outstanding when the agent reaches a terminal state is SETTLED BY THAT TERMINAL. The agent's run
// id does not exist before admission, so the waiter cannot subscribe ahead of it: the waiter MUST
// capture the run-lifecycle stream cursor BEFORE admitting, then subscribe and catch up from that
// captured cursor, settling from whichever source presents the terminal first and deduping by
// `(runId, runVersion)`. Subscribing merely before the verb returns is insufficient and MUST NOT be
// relied on — a live subscription opened after admission never resends the terminal that landed in
// between, which is the one window this ordering closes.
interface AgentBridgeWaitArguments {
  handle: AgentBridgeHandle;
  // A REQUEST, not a grant: the daemon caps it at 10 seconds and waits the capped figure, never the
  // caller's. The cap and the close rule's 15 seconds live beside the bridge's argument schema in the
  // agent crate's tool contracts (`crates/sidekicks-agent/src/tools/`), and the handler declares none of
  // its own.
  timeout_seconds?: number;
}
interface AgentBridgeWaitResult {
  handle: AgentBridgeHandle;
  // Six arms. `running` carries what the agent has produced so far; the five terminals
  // carry the output it produced. `finished_with_nothing` is the honest arm for an agent that reached
  // the end having produced nothing: reporting it as `finished` with empty output would present a
  // non-answer as an answer, and reporting it as `failed` would claim something went wrong.
  // `canceled` is a run the bridge closed; `interrupted` keeps its conversation.
  state: "running" | "finished" | "finished_with_nothing" | "failed" | "canceled" | "interrupted";
  // The text produced, or — where `agent_run` named an `output_schema` — the agent's final answer as
  // the object that fits it.
  output: string | Record<string, unknown>;
}

// agent_stop — interrupt what the agent is doing now. The daemon reaches the provider running it
// directly (an interrupt on its Codex thread, an interrupt on its Claude Code process); the agent keeps
// its conversation and the handle stays addressable, so `agent_message` gives it more work and whoever
// reached it learns the outcome on its next wait.
interface AgentBridgeStopArguments {
  handle: AgentBridgeHandle;
}

// agent_close — end the bridge's hold on the agent: any work in progress stops, its conversation ends
// and the handle stops resolving, so a later verb naming it answers `failed`. The daemon ALSO closes a
// run on its own initiative — no provider tells a tool server that its caller was stopped, so an agent
// whose caller has gone would otherwise run on, billed, with nobody reading it. The daemon closes a run,
// and interrupts what it was doing, once its caller has had neither a wait in flight nor a turn running
// for 15 seconds, and at once when the caller's process exits, so an abandoned agent is interrupted
// within 25 seconds. The daemon drives every caller's turns, so a lead busy with its own long command,
// or thinking long between two waits, keeps its run.
interface AgentBridgeCloseArguments {
  handle: AgentBridgeHandle;
}

// agent_list — the agents `agent_run` started in this session that are still open, a finished one
// included, since it can still take a message until it is closed; the one verb that names no target.
// Each row carries the handle, the name the agent was run by, the provider running it, and its state,
// which is what the session's own tree draws its mark of which provider is running an agent from. The
// verb spellings are plumbing and never reach a screen: a row says what the agent is doing, not which
// verb carried it.
interface AgentBridgeListArguments {}
interface AgentBridgeListResult {
  agents: Array<{
    handle: AgentBridgeHandle;
    agent: string; // the provider-carrying name the agent was run by
    providerName: ProviderId; // the provider actually running this agent, which need not be the lead's
    state: AgentBridgeWaitResult["state"];
  }>;
}
```

**Why no receipt growth.** A peer-invoked child's spend lands in the account row of the account the target agent ran on, an ordinary row under the provider it ran on. Causation rides the child run's own `runs` row, its `parent_run_id` and `reached_by` (`parentRunId` + `reachedBy` on the wire), not a receipt roll-up, so the causal fact is recorded where it happened, and every provider's rows keep summing to its subtotal and the subtotals to the session total unchanged.

**The definition verbs, with the storage folded under them.** The list's reply carries the binding fold above and each definition's origin facts; create gains the bindings, the icon, the hue, the scope, the hooks and the memory scope; update replaces the bindings and the hooks whole and can reattach an orphaned record; delete removes a provider's own file with the agent; export and import move definitions through a file the person picks. The provider columns fold into ONE bindings column on the definition table, beside nullable columns for the icon and the hue — a stored JSON value rather than a child table, because the corpus's convention carries a bounded list that is always read with its row inline, which the tool allowlist on that same table already does, and a binding is never queried across definitions. A definition from a provider's own file keeps in the store only what that file cannot hold — the icon, the accent and, for a Codex agent, its hooks and memory scope — attached to the file by its name and location, and the name index is unique per origin and scope.

**Two library readings are derived on the list reply.** How many workflows bind a definition is `workflowUsage`, a fold over the workflow definitions on the machine, and when a definition was last used is `lastUsedAt`, a fold over the session runs and workflow runs that record their resolved-from definition. Both are computed per reply and never stored, so the card, the library's last-used order and the delete confirmation read figures that are true when they are drawn; where a source cannot be read, its reading is absent rather than zero.

**How a saved agent reaches a session.** Claude Code receives native agents in `initialize.agents`. The map omits permission modes and excludes hooks and tool servers from plugin agents. An explicitly chosen native role leads its own conversation with `--agent` and keeps its captured instructions and settings. A private inline declaration requires the original file revision and the launch's server permissions. A winning native turn bound uses `maxTurns` on a helper and `--max-turns` on an independent process, subject to the session's step backstop. That map is fixed for the process's life, so a save reaches a running Claude Code session by a resume at the session's next idle moment — no turn and no background task running — with the new map; several saves before that moment make one restart and one `conversationReloaded` notice. On Codex a role file carries the agent, and what a role file cannot carry — its hooks, tool servers, sandbox and memory — rides the conversation's `thread/start` configuration, the hooks with their trust records and, for a helper the lead starts, gated on that helper's agent type, each handler kind Codex does not run answered by the daemon on a tool-hook row; a save reaches a running Codex session by forking the lead's conversation on the running service.
