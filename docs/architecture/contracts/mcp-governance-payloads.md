# MCP Governance Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Plan-022 — MCP Governance Contract Surfaces

Governed by [Spec-024](../../specs/024-mcp-server-configuration-and-governance.md). The `mcp.*` operations register against the Plan-005 `MethodRegistry` when Plan-022 lands (the CP-005-2 late-namespace pattern; `mcp.subscribe` rides the Plan-005 streaming primitive, the `session.event.subscribe` consumer shape); the event payloads mirror [Spec-005 §MCP Governance (`mcpGovernance`)](../../specs/005-session-event-taxonomy-and-audit-log.md#mcp-governance-mcpgovernance) (registered into contracts by Plan-004 T1.9; payloads authored by Plan-022 — the emitter-authors-payload precedent); the status read model consumes the Plan-003 `McpServerStatusUpdate` seam (provider-driver-capability-payloads.md). Authorization: every mutating operation is open to this machine's own client or any linked device, and no session, with no policy check and no ownership refusal — no `ApprovalCategory` value is added. Idempotency: every governance mutation — and the receipted operational commands `mcp.server.signIn` and `mcp.server.signOut` — carries the mandatory requester-generated UUID `clientIdempotencyKey` (Spec-004's mandatory requester-generated key; the intervention-surface precedent) with a durable receipt that returns the saved result on a retry, per Spec-024 §Authorization (`mcp.server.reconnect` is unreceipted). Error codes: [error-contracts.md §MCP Governance](./error-contracts.md#mcp-governance). Sanitization: no payload below carries config values, env-var values, header values, tokens, or unsanitized paths (Plan-022 I-022-1: credential custody is exactly what ADR-038 records) — raw `scopeRef` filesystem paths included: durable event payloads identify a binding by the path-free audit ref (`McpServerBindingAuditRef` below), never the path itself; `serverName` / `toolName` are untrusted provider-adjacent strings, `FreeFormText<MAX>`-bounded under the trust-boundary header's free-form text rule, classified as non-PII infrastructure identifiers per Spec-024 §Status Observation and Events. Identity throughout is the scope-qualified binding `(provider, scope, scopeRef, serverName)` per Spec-024 §Unified Inventory — a **discriminated union on `scope`**, so an invalid shape (`scopeRef` on `user`, or a missing `scopeRef` on `project`/`local`) is a schema-level rejection, never a service-layer surprise or a collapsed primary key. The three writable scopes exist on every provider: Codex has no private per-project layer, so its `local` scope is the daemon's emulation described with the operations below. A binding's `provider` is the open `ProviderId`, checked against the registered drivers wherever a request or a provider's reading brings one in; a name with no driver is refused, and a stored row keeps the name as it was written. Two grains share this section deliberately: the config **binding** above and the Plan-003 **runtime-binding leg** (`sessionId` + `bindingId`) — live per-session state (status legs, live mutation results, reconnect targets) always keys by leg, never by collapsing legs into the binding scalar.

```ts
// ---- Primitives (Spec-024) ----
type McpBindingScope = "user" | "project" | "local" | "plugin" | "connector" | "managed"; // scope axis of the binding identity; the first three are writable on every provider, `plugin` names a server an installed plugin carries, and `connector` and `managed` (read-only, the servers a provider brings itself: Claude Code's) name a claude.ai connector and an organization's server: user = the provider's own user configuration, read on the page as `All projects`; project = the project's own file in the repository (Claude Code's `<project>/.mcp.json`, Codex's `<project>/.codex/config.toml`), `This project · in the repo`; local = one project, declared outside the repository (Claude Code's per-project entry in its user configuration; on Codex, an encrypted entry in the daemon's store supplied only to app sessions in that project), `This project · not in the repo`. Scope-applicability is PER OPERATION (see the operations block)
type McpApplicationGrade = "liveReconcile" | "userConfigWrite" | "nextRun" | "daemonEnforced"; // when/where a mutation takes effect — honest, typed, never silent (parity-triad degrade-honestly): live session set / provider config store (subsequent runs) / next-run composed config / daemon decision layer (immediate)
type McpApprovalMode = "auto" | "prompt" | "writes" | "approve"; // Codex-native vocabulary adopted as the normalized set; Claude-side enforcement is daemon-owned (Spec-024 §Tool-Level Overrides)

// The scope-qualified server binding (Spec-024 §Unified Inventory): identity is (provider, scope,
// scopeRef, serverName) — never merged across providers OR scopes. Same-named servers in two scopes
// are distinct configurations with independent status and overrides; collapsing them would bleed
// overrides across configurations.
// Structural validity is type-level (an internally tagged enum on `scope`), not service-layer:
// `user` FORBIDS scopeRef (persisted as '' in the daemon tables), and `project`/`local` REQUIRE a
// canonical non-empty scopeRef (the project root), so unrelated projects can never collapse onto
// one empty-string PK component. Payload/read-model types compose this union via intersection
// (never `interface extends` — unions don't extend).
// A plugin binding carries the provider's plugin identity in scopeRef. Claude Code uses the
// plugin name. Codex uses name@marketplace or name@marketplace@remotePluginId. Keep the whole
// token when saving or applying permissions. The server joins a session only if switched on.
// Its declaration changes only with the plugin, so mcp.server.upsert and
// mcp.server.delete refuse it; mcp.server.enabled.update and the tool overrides target it.
// A binding in a scope the person writes, its declaration in a provider's own config. A `project`
// or `local` scopeRef is the project's root folder, with `place`, the WSL 2 distribution it is in,
// its path in Linux form there; absent elsewhere, so one path in two distributions is two roots.
// `WslPlace` and `PlacedPath` are `@ai-sidekicks/contracts/place`'s `{ distro: string }` and `{
// path: string; place?: WslPlace }`.
type McpWritableBindingRef =
  | { provider: ProviderId; scope: "user"; serverName: string }
  | {
      provider: ProviderId;
      scope: "project";
      scopeRef: string;
      place?: WslPlace;
      serverName: string;
    }
  | {
      provider: ProviderId;
      scope: "local";
      scopeRef: string;
      place?: WslPlace;
      serverName: string;
    };
// Two read-only arms name the servers a provider brings itself, Claude Code's today, listed in the page's
// `claude.ai · <account name>` group of each account and its `Organization` group: a claude.ai connector, its scopeRef the provider account's id (connectors
// are that claude.ai account's own) and its serverName the display name Claude Code reports
// (`claude.ai Slack`); and an organization's server, from `managedMcpServers` or `managed-mcp.json`,
// with no scopeRef and its address served as the host only. upsertServer and removeServer refuse both,
// and the tool overrides apply to both; setEnabled takes them with a projectRoot, the switch for
// that project.
type McpReadOnlyBindingRef =
  | { provider: ProviderId; scope: "connector"; scopeRef: string; serverName: string }
  | { provider: ProviderId; scope: "managed"; serverName: string };
type McpServerBindingRef =
  | McpWritableBindingRef
  | { provider: ProviderId; scope: "plugin"; scopeRef: string; serverName: string }
  | McpReadOnlyBindingRef;

// Event-side binding identity (Spec-024 §Status Observation and Events): path-free. scopeRef
// (canonical project root / keying directory) is a user-specific filesystem path — a Spec-020
// durable-tier PII class — and event payloads are durable and re-read on every rebuild, so the raw path never
// enters them: an event names the provider, the scope and the server, and nothing else.
// Requests and inventory reads keep the full McpServerBindingRef (transient wire / the person's read,
// not durable audit rows).
interface McpServerBindingAuditRef {
  provider: ProviderId;
  scope: McpBindingScope;
  serverName: string;
}

// The binding's id on the wire: opaque and path-free, the lowercase hex of a blake3 hash over the
// binding's whole key (provider, scope, scopeRef, the root's distribution, serverName), so it is the
// same on the binding's mcp.server.list entry and on every status notice about it, and across the
// daemon's runs. The audit ref names a binding to a person; this id places every status notice on
// its row, which the audit ref alone cannot where two bindings share it (two project roots with a
// `github` server, or one root in two WSL 2 distributions). A page never re-reads the list to place
// a notice.
type McpServerBindingId = string; // 64 lowercase hex digits

// The server the provider names on the call resolves against that session's servers.
// A workflow step names its binding directly. The ask records this answer for later rule
// matches and removals. The delivered tool name is never parsed to derive the binding.
// A provider built-in or a tool the daemon hosts for callbacks has no governed binding.
type McpEffectiveBinding = McpServerBindingRef | null;

// mcp.server.upsert config input — the normalized governed surface, discriminated on transport.
// Env-var and header VALUES are write-only credential-adjacent material: accepted here, passed only
// to the sanctioned provider write path, NEVER round-tripped in inventory reads or event payloads
// (names may appear; values never do). Which transports and members a provider takes is that
// provider's own declaration, the tool-server transports and fields in its driver's descriptor,
// which `provider.list` carries as `mcp: {transports, configMembers, isLocalScopeEmulated}`: the
// form checks against it as the person types, and the daemon checks the request against the
// binding's provider again, refusing a transport or member that provider does not declare with
// mcp.server.configInvalid before anything is written. `isLocalScopeEmulated` is true where the
// daemon keeps the project's private declaration in its own store. Under the project chooser
// the form reads `Not in Codex sessions started in a terminal`. The comments below name the
// provider whose native field each member is.
// EVERY SCOPE TAKES WHAT THE PERSON TYPES: at `project` scope the values are written into the
// project's file in that provider's own format, as at the other scopes. A declaration may name a
// variable in place of a value — a Claude Code `env` or `headers` value written as a `${VAR}` or
// `${VAR:-default}` reference, a Codex server naming its variables through `envVars`,
// `envHttpHeaders` and `bearerTokenEnvVar`. On Claude Code the daemon expands the references from
// the session's own start environment before it sends the server set, holding the expanded value
// only for that call and never storing or logging it.
// PRESERVATION RULE (Spec-024 §Configuration Mutation): upserts are read-modify-write over the
// provider's own declaration — provider fields this union does not model (or the request does not
// carry) are preserved, never erased. A Codex `user` write is one `config/batchWrite` of
// field-granular key paths under the version the daemon read before it, then
// `config/mcpServer/reload`; a Codex `project` write is a format-preserving edit that keeps the
// file's comments and layout, and the regenerated Claude declaration starts from the observed
// current one. An optional member written `?: T | null` is clearable: absent keeps the provider's
// value, and `null` removes the member from the provider's entry.
type McpServerConfigInput =
  | {
      transport: "stdio";
      command: string; // executable; non-empty, NUL-rejected
      args?: string[] | null;
      env?: Record<string, string> | null; // write-only values (see above)
      envVars?: string[] | null; // Codex's `env_vars` — variable NAMES the server inherits from the environment Codex starts in
      enabled?: boolean; // whether the server is on; unset keeps the provider's value. Written to the provider's own field where it has one, else kept as the daemon's per-server enabled overlay
      required?: boolean; // Codex's `required` — thread start/resume fails if the server cannot initialize
      startupTimeoutSec?: number | null; // Codex's native timeout
      toolTimeoutSec?: number | null; // Codex's native timeout
    }
  | {
      transport: "http" | "sse"; // "sse" is a Claude Code transport; Codex declares none
      url: string; // absolute http(s) URL, taken as typed and passed to the provider write path as typed, a user name or password in it included. That user name and password and the query-string VALUES are write-only credential-equivalent material: accepted, passed on — never round-tripped (the view serves query param NAMES)
      headers?: Record<string, string> | null; // write-only values (see above)
      bearerTokenEnvVar?: string | null; // Codex's `bearer_token_env_var` — the env-var NAME, never the value
      envHttpHeaders?: Record<string, string> | null; // Codex's `env_http_headers` — header NAME → env-var NAME (both references, no values; resolved provider-side at connect time)
      oauthScopes?: string[] | null; // Codex's `scopes` — OAuth scopes requested for the server's auth flow
      oauthResource?: string | null; // Codex's `oauth_resource` — the RFC 8707 resource indicator for the flow
      enabled?: boolean;
      required?: boolean; // Codex's (as above)
      startupTimeoutSec?: number | null; // Codex's (as above)
      toolTimeoutSec?: number | null; // Codex's (as above)
    };

// Redacted normalized config view (Spec-024 §Unified Inventory): the read-back of what
// mcp.server.upsert wrote — every non-secret field preserved, secret VALUES structurally absent
// (env/header/query-param NAMES only), so mcp.server.read supports read/edit workflows without the
// daemon ever serving credential material. command/args are process-visible strings the person
// authors — the same documented residual class as serverName/toolName in the preamble; the URL is
// NOT in that class (an http URL is not a process argument): it serves query-redacted below.
type McpServerConfigView =
  | {
      transport: "stdio";
      command: string;
      args?: string[];
      envVarNames?: string[]; // the env map's KEYS; values never round-trip
      enabled?: boolean;
      required?: boolean; // Codex's, as on input
      startupTimeoutSec?: number;
      toolTimeoutSec?: number;
    }
  | {
      transport: "http" | "sse";
      url: string; // QUERY-REDACTED: scheme + host + path only (a user name or password, like the query values, is credential-equivalent and never round-trips)
      urlQueryParamNames?: string[]; // the query string's parameter NAMES when one existed; values never round-trip (the env/header names-not-values discipline)
      headerNames?: string[]; // the header map's KEYS; values never round-trip
      bearerTokenEnvVar?: string; // an env-var NAME (Codex's), safe to serve
      envHttpHeaders?: Record<string, string>; // Codex's — header NAME → env-var NAME: a name→name reference map, round-trips verbatim
      oauthScopes?: string[]; // Codex's `scopes` and Claude Code's `oauth.scopes` — non-secret auth references, round-trip verbatim
      oauthResource?: string; // Codex's — non-secret auth reference, round-trips verbatim
      enabled?: boolean;
      required?: boolean;
      startupTimeoutSec?: number;
      toolTimeoutSec?: number;
    }
  | {
      transport: "ws"; // a Claude Code transport, listed but never probed, so its status reads unknown until a session reports it
      url: string; // query-redacted, as above
      urlQueryParamNames?: string[];
      headerNames?: string[];
    };

// Per-leg live status (Spec-024 §Unified Inventory): one config binding can back several concurrent
// sessions' connections; the Plan-003 seam keys observations by runtime-binding leg, and the
// inventory preserves that grain instead of overwriting divergent leg states into one scalar.
interface McpServerLegStatus {
  sessionId: SessionId;
  bindingId: string; // the Plan-003 runtime-binding leg key (provider-driver-capability-payloads.md McpServerStatusUpdate) — NOT this section's config binding
  status: McpServerStatus;
  observedAt?: string; // ISO-8601 of this leg's newest observation
  // Present only on a leg reading "failed" whose session runs in a WSL 2 distribution, because the
  // server's command or arguments name a Windows program, which cannot run there; the leg's session
  // names the distribution. The selected view reads `Its command names a Windows program, which
  // cannot run in Ubuntu. Use the program's name without its folder.`, and a bare command name such
  // as npx is looked up in the distribution and is not marked. One member on the leg, not a status
  // of its own.
  failedReason?: "commandNotRunnable";
}

// Where a provider's own configuration takes a declaration's place, switches it off or keeps it
// out: a project root or settings file at a path, or a managed layer the provider reads from no
// file: an administrator's `deviceManagement` (a device-management profile) or
// `organizationCloud` (the policy the provider fetches for the organization).
type McpOverrideOrigin = PlacedPath | { managedLayer: "deviceManagement" | "organizationCloud" };

// The policy that keeps a server out of a provider's sessions: a list of refused servers names it;
// a list of the only admitted servers is in force and leaves it out; a lock admits only plugins'
// and the administrator's servers; a requirement's list of the servers it may start leaves it out;
// a requirement's list of its plugin's servers leaves it out, or other plugins set a list and its
// plugin sets none.
type McpKeepOutPolicy =
  | "deniedMcpServers"
  | "allowedMcpServers"
  | "strictPluginOnlyCustomization"
  | "mcpServersRequirement"
  | "pluginMcpServersRequirement";

// Why a provider's policy keeps a server out of its sessions and where that policy is set.
// `projectRoot` is the project whose own settings set it, keeping the server out of that project's
// sessions alone; `providerAccountId` the account whose organization sets it, keeping the server
// out of that account's sessions alone; neither present, it keeps the server out of every session.
interface McpPolicyKeepOut {
  policy: McpKeepOutPolicy;
  origin: McpOverrideOrigin;
  projectRoot?: PlacedPath;
  providerAccountId?: ProviderAccountId;
}

// A policy that bears on every server a provider runs: `managedMcpFile`, an administrator's file
// takes over which servers the provider loads; `serviceToolsRefused`, the requirements leave the
// app's own tool server out, so the provider's sessions run without the tools the app serves.
// Every layer either reads is machine-wide, so it names no account; `origin` is present where the
// provider's reading names one.
interface McpProviderPolicy {
  provider: ProviderId;
  policy: "managedMcpFile" | "serviceToolsRefused";
  origin?: McpOverrideOrigin;
}

// Inventory read model (mcp.server.list / mcp.server.read): four merged sources per binding —
// provider-declared config, live status (McpServerStatus, provider-driver-capability-payloads.md
// seam), the binding row, the override rows. A DISCRIMINATED PAIR on bindingStoreUnavailable
// (Spec-024 §Fallback Behavior): the normal arm serves all four sources; the degraded arm (binding
// store unreachable) serves the provider-observed sources only, with every store-dependent field
// STRUCTURALLY ABSENT rather than fabricated (tools, whose sources need the override rows, and the
// daemon's enabled overlay live in the unreachable store).
// All mutations fail closed while degraded.
type McpServerInventoryEntry = McpServerBindingRef & {
  serverBindingId: McpServerBindingId; // the id every status notice about this binding carries
  pluginLabel?: string; // plugin name with marketplace when available. Keep scopeRef opaque, even when this label is absent.
  config: McpServerConfigView; // the redacted normalized declaration (see above)
  status: McpServerStatus; // deterministic aggregate over legs[]: most severe current live-leg status (failed > needsAuth > unknown > starting > connected — a live leg whose observation source is lost reports "unknown": lost observability outranks known-healthy states, never a concrete failure), else newest machine-probe observation, else "unknown" — never fabricated; on a plugin's server, the provider's own verdict on its plugin, read during this read, decides it over all of these: "failed" where the plugin did not load, "unknown" where the plugin list did not say whether it loaded (it could not be read, or left the plugin out)
  legs?: McpServerLegStatus[]; // per-leg session-feed observations; absent when no live leg exists. Legs are LIVE-session observations with a bounded lifecycle: when a leg's backing runtime binding closes (session end / driver exit), the daemon retires it and recomputes the aggregate — a terminated session's last status never pins `status`
  observedAt?: string; // ISO-8601 of the newest status observation backing `status`; where the provider's verdict on the server's plugin decides `status`, the time of this read
  failureReason?: string; // the deciding stdio leg's last sanitized error, the machine probe's newest failure text, or the provider's own reason for not loading the plugin that declares the server, read with its plugin list (on Claude Code, the `errors` of the plugin's row in `claude plugin list --json`, run with no session on each `mcp.server.list` and `mcp.server.read`); at most `ERROR_MESSAGE_MAX_LEN` code points, sanitized (no credential, address query or file path); present only while one of those decides a `failed` status
  supersededIn?: McpOverrideOrigin[]; // unique entries, each a `{path, place?}` (`place` the WSL 2 distribution a path is in) or a `{managedLayer}`: each a project root where another binding of this provider is the effective one, by the provider's order (a project's `local` binding over its `project` one, either over the `user` one, matched by serverName; on Claude Code a plugin's server or a connector also matched when it points at the same address or command), or, on Codex, the settings file (the person's or a project's) or the administrator's layer written in no file (`deviceManagement` for a device-management profile, `organizationCloud` for the policy the provider fetches for the organization) whose entry overrides a lower layer's server field by field; the daemon already resolves this to send each session its effective set (Spec-024 §Status Observation and Events), so it serves the answer rather than the page working it out. The page reads a project root as `Not used in <project>: its own <name> takes its place.` and a settings file or a managed layer as `Overridden by <file or layer>`. Absent where the binding is used wherever it applies; never empty
  disabledIn?: McpOverrideOrigin[]; // unique entries, each a `{path, place?}` (`place` the WSL 2 distribution a root is in) or a `{managedLayer}`. Claude Code: the project roots where this server is switched off — by `disabledMcpServers` in the person's own `~/.claude.json`, which Claude Code's own `/mcp`, a session's switch and this page's switch for a project write; the server stays out of those projects' sessions and the page reads `Off in <project>` beside its state, dimmed, once per project. Codex: the settings file or the administrator's layer written in no file whose entry switches the server off. Absent where nothing switched it off; never empty
  organizationManaged?: boolean; // whether the account's organization manages the connector's sign-in, as the provider's own connector list reads it. Present only on a connector whose list was read; absent on every other row and where the list could not be read, which a client renders as unknown, never as not managed
  isSignedIn: boolean; // native status or a grant held by the service
  canSignIn: boolean; // an applicable account may sign in through this route
  canSignOut: boolean; // a readable, revocable native grant or an existing shared grant, even when policy blocks sign-in
  signInByProvider: boolean; // the selected account handles this sign-in
  observedSignIn?: Sha256Hex; // opaque comparison of the binding, sign-in owner and target, echoed on a displayed action
  keptOutBy?: McpPolicyKeepOut[]; // unique entries, each a policy a provider applies that keeps this server out of its sessions, with where it is set and, where it reaches one project or one account only, which; the page reads it as the dimmed `Off by policy` marker beside the state word, which stays one of the five. Absent where no policy keeps the server out; never empty
} & (
    | {
        bindingStoreUnavailable?: never; // the normal (binding-store-available) arm
        enabled: boolean; // whether the binding is on: the provider-declared enabled state composed with the daemon's enabled overlay where the binding keeps its switch there (the overlay lives on the binding row)
        tools: McpToolReading[]; // the server's latest list followed by unlisted tools with saved overrides
      }
    | {
        bindingStoreUnavailable: true; // degraded read: binding store unreachable — mutations fail closed (Spec-024 §Fallback Behavior)
        enabled?: boolean; // the provider's own enabled field only; ABSENT for a binding whose switch the daemon keeps as its enabled overlay — the overlay lives in the unreachable store, and a fabricated value would be a lie
      }
  );

// One tool's settings as the page draws them, every per-tool value saying where it came from: each
// facet's value IN FORCE, resolved by the daemon from the server's own declaration and the person's
// override row, and its source — "server" (`The server's own`) or "override" (`Set here`). Under an
// override the setting also carries `serverValue`, the server's own value a clear returns to (for
// Codex, the preserved native baseline; for Claude Code's approval facet, `prompt`, never `auto`),
// so the page's control lists only the facet's values and choosing the server's own one sends
// mcp.toolOverride.clear for that facet instead of a set. The client draws all of it and derives
// none.
type McpToolSetting<OverrideValue, ServerValue = OverrideValue> =
  | { source: "server"; value: ServerValue }
  | { source: "override"; value: OverrideValue; serverValue: ServerValue };
type McpToolSettingSource = McpToolSetting<unknown>["source"];
type McpAssignableIdempotencyClass = "idempotent" | "compensable"; // the classes a person assigns; manualReconcileOnly is the floor a clear returns to, never set
interface McpToolReading {
  toolName: string; // original name for the selected binding, dispatch and overrides
  toolWord?: string; // shared PascalCase word from toolName alone, when available
  title?: string; // display text from the current listing, preserving the server's spelling
  isListed: boolean; // only listed tools appear as workflow choices. Settings keeps unlisted tools so a person can clear the override
  description?: string; // the server's own text from its newest tool list (a live session's, else the machine probe's), cut to PROVIDER_TOOL_DESCRIPTION_MAX_LEN code points; absent where the server gives none or only blank text, or where that list does not name the tool
  enabled: McpToolSetting<boolean>; // with no override: the provider config (for Codex, the preserved native baseline)
  approvalMode: McpToolSetting<McpApprovalMode>; // with no override: the provider default, in the normalized vocabulary
  idempotencyClass: McpToolSetting<McpAssignableIdempotencyClass, "manualReconcileOnly">; // with no override: the manualReconcileOnly floor, the only class a server's own reading holds
}

// The override REQUEST shape (mcp.toolOverride.update): the facets the request touches; an absent
// facet is left as it stands. At least one facet is REQUIRED — a toolName-only override is
// meaningless and the canonical DDL rejects the all-NULL row, so the Rust type's garde check
// requires "enabled, approvalMode, or idempotencyClass present" and a facet-less request dies as a
// typed validation error, never a constraint failure.
interface McpToolOverride {
  toolName: string;
  enabled?: boolean;
  approvalMode?: McpApprovalMode;
  idempotencyClass?: McpAssignableIdempotencyClass;
}

// The facet mcp.toolOverride.clear clears. One per request: the page clears the one facet the
// person returned to the server's own value, and the tool's other facets stand.
type McpToolOverrideFacet = "enabled" | "approvalMode" | "idempotencyClass";

// Per-facet application grades for override mutations (Spec-024 §Tool-Level Overrides): Codex
// enabled/approvalMode materialize into native config fields in the user or project file
// (userConfigWrite) or in the encrypted private declaration for `local` (nextRun).
// Claude enforces them at the daemon approval/resolution layer (daemonEnforced, immediate).
// Present keys mirror the facets the request touched (or reverted, on clear).
interface McpToolOverrideApplication {
  enabled?: McpApplicationGrade;
  approvalMode?: McpApplicationGrade;
  idempotencyClass?: "daemonEnforced";
}

// Per-leg live-application outcome (Spec-024 §Configuration Mutation — partial outcomes are typed,
// never masked): a durable-success/live-failure mutation is a SUCCESSFUL response reporting the
// durable grade plus the failing legs — never a post-commit JSON-RPC error inviting an unsafe retry,
// and never a blanket success hiding a live failure.
interface McpLiveApplicationResult {
  sessionId: SessionId;
  bindingId: string; // the Plan-003 runtime-binding leg key
  outcome: "applied" | "failed";
  errorCode?: string; // e.g. provider.unavailable or mcp.server.configUnreadable on a failed leg
  detail?: string; // sanitized — never config values or unsanitized paths
}

// ---- Operations (12; JSON-RPC per ADR-009) ---- Reads:
//   mcp.server.list      {refresh?: boolean} → {servers: McpServerInventoryEntry[],
// failedProviders: {provider: ProviderId, cause: string}[], failedRoots: {provider: ProviderId,
// root: PlacedPath, cause?: "noAccess"}[], failedAccounts: {provider: ProviderId,
// providerAccountId: ProviderAccountId}[],
// failedConfigFiles: {provider: ProviderId, file: "personConfig" | "pluginList" |
// "administratorServers"}[], providerPolicies?: McpProviderPolicy[]}
// // each provider is read on its own: one whose read fails is left out of `servers` and named in
// `failedProviders` with its cause, sanitized (no credential, URL query or path outside a web
// address) and capped at the error message's length; the other providers' rows still list.
// A project root part of whose config a provider's read could not read is named in `failedRoots`
// with that provider, carrying no system error text; its other servers and every other root's still
// list. A root is named once, its `cause` (McpRootReadFailureCause) saying why where the provider's
// driver knows: `noAccess` where the part of the read that names the root was refused access by the
// system; absent otherwise. Claude Code's driver names a root whose `.claude.json` key cannot be
// worked out, or whose `.mcp.json` the system refused it access to, which reads as holding no
// servers; a refused shared or local settings file sets nothing and names no root, as Claude Code
// reads it. `failedAccounts` names each provider account whose servers did not read: its
// connectors and its organization's servers are left out. `failedConfigFiles` names each
// provider-wide file the system refused the provider access to: `personConfig` (its `user` and
// `local` servers are left out), `pluginList` (every plugin's servers are left out) or
// `administratorServers` (the organization's servers that file declares are left out; the
// provider starts without it, as without the file).
// Neither carries system error text or a path.
// `providerPolicies` holds each policy that bears on every server a provider runs, the page's
// provider policy line; absent where none does
//   mcp.server.read       McpServerBindingRef → {server: McpServerInventoryEntry} // a driver's
// refusal answers by its code (`provider.unavailable`, `provider.timeout`); any other failure of
// the provider's read is an internal error. Here and on every method below that names a binding
// (mcp.server.upsert, mcp.server.delete, mcp.server.enabled.update, mcp.toolOverride.update,
// mcp.toolOverride.clear, mcp.server.signIn, mcp.server.signOut and mcp.server.reconnect), a
// binding no provider lists is refused mcp.server.configUnreadable where the part of its provider's
// config that may declare it could not be read: its root read in part, the person's config file
// refused (for `user` and `local`), its account's servers unread (for a connector), the
// administrator's file refused or any account's servers unread (for an organization's server), or
// the plugin list refused (for a plugin's server); it is refused mcp.server.notFound otherwise. A
// change whose binding's entry sits in a file the system refused access to is refused
// mcp.server.configUnreadable.
//   mcp.subscribe {} → AsyncIterable<EventEnvelope | McpServerBindingRef & {type:
// "mcp.server.config.changed"} | McpServerStatusChangedNotice> // live-tail of every mcpGovernance
// envelope as appended, a live notice after each edit to a binding (an add, a change, a switch, a
// tool override or a removal, from any client), and a live notice of each status change; neither
// notice is written to any log; a page showing the binding reads it again with mcp.server.read
// (sentinel- and session-bound alike; Plan-005 streaming primitive, session.event.subscribe
// consumer shape). Gap-free by ORDERING, not by cursor: a (re)connecting client opens mcp.subscribe
// FIRST, then reads mcp.server.list — the subscribe acknowledgment precedes the stream's first
// delivery (the Plan-005 I-005-9 wire-ordering invariant), so registration is live before the
// snapshot read and an event concurrent with the snapshot arrives on the stream instead of falling
// between snapshot and subscription (re-observation is harmless — governance envelopes and status
// notices are re-entrant state updates; omission is impossible). A settled sign-in's history is the
// sentinel session's log; a status change has none (Spec-024 §Status Observation and Events)
//   mcp.registry.search {query: string, cursor?: string} → {servers: McpRegistryServer[],
// nextCursor?: string} // `Browse servers`: a search of the public MCP Registry (`GET
// /v0.1/servers?search=<query>&version=latest` on registry.modelcontextprotocol.io), made by the
// daemon only when the person types and caching nothing past the page. A query holding fewer than
// MCP_REGISTRY_MIN_QUERY_LENGTH (3) code points once the whitespace JavaScript's `trim()` takes is
// trimmed from both ends, the one rule the daemon and a client count by, is
// sent nowhere and answers `{servers: []}`, never a refusal, since the registry refuses one that
// short; the contracts export the constant, and a client searches only from that length. Each
// result carries its title or name, description and version, whether it runs as a package (its
// `version`, `runtimeHint`, and its `runtimeArguments` and `packageArguments`, each a typed
// McpRegistryArgument) or at an address (its `remotes`, each `url` an McpRegistryTemplate, with its
// `headers`), and each environment variable and header as an McpRegistryInput. A value the registry
// writes as a template (a `{name}` placeholder, read as the registry reads one: `{`, one or more
// characters other than `}`, then `}`), each placeholder naming a declared variable, travels split
// into its parts in order, fixed text and variable names, with those variables, a secret header's
// or environment variable's included: the template is the publisher's text, and the secret is the
// variable the person types. One reader in the daemon splits every template, so no client parses
// braces. Never copied: any default, a variable's own value or default, and a header's or
// environment variable's value with no placeholder, which the form asks for as an empty place; a
// header's or environment variable's value whose placeholder names no declared variable keeps no
// template, and the form asks for it as a plain value; an argument keeps such a placeholder in its
// fixed text, as the registry reads it, and a secret argument carries a value only as a template
// that names a declared variable. A package, remote, environment variable, header or argument whose
// record does not read leaves only itself out; a server is left out only when its name, description
// or version does not read. Each input, variable and argument carries the `choices` the server
// names, as text in the registry's order, each within MCP_REQUEST_TEXT_MAX_LEN; a list longer than
// MCP_REGISTRY_CHOICES_MAX_COUNT (`crates/sidekicks-mcp/src/registry_search.rs`), or holding one
// past that cap or not text, carries none, and the input is asked as a typed place, so a cut list
// never offers fewer values than the server names. A pick fills the add form; the person still adds
// the server and types every secret. A search that cannot leave this machine is refused
// mcp.registry.noNetwork: the registry's name does not resolve and this machine has a route to no
// internet address, or a connect finds no route and this machine has a route to none of the
// registry's addresses or, where they cannot be looked up again within two seconds, to no internet
// address (one probe address per family from the documentation ranges, asked of the route table
// with no packet sent; an address family the system has turned off has no route). A route
// anywhere, or a route check that fails, answers provider.unavailable; a search with no whole reply
// in time provider.timeout; any other failure to read a page (a refused connection, a bad status, a
// page past the size bound or one that does not read) provider.unavailable.
// Non-reads (open to this machine's own client or any
// linked device, with no policy check; every operation except mcp.server.reconnect carries the
// MANDATORY clientIdempotencyKey: string — requester-generated UUID; a retry under the same key
// returns the saved result from the durable receipt, Spec-024 §Authorization). The governance
// mutations below finalize their receipt with their store writes and emit no governance event;
// mcp.server.signIn, mcp.server.signOut and mcp.server.reconnect are operational commands —
// mcp.server.signIn is receipted but its durable trace is the asynchronous
// mcp.server.signIn.completed, emitted exactly once per completed sign-in (an abandoned sign-in, or
// one ended by a newer attempt, leaves only its expiring receipt); mcp.server.signOut is receipted,
// and it and reconnect show through the status notices they induce; reconnect is unreceipted:
//   mcp.server.upsert      McpWritableBindingRef & {clientIdempotencyKey: string, config:
// McpServerConfigInput} → {server: McpServerInventoryEntry, applied: McpApplicationGrade,
// liveResults?: McpLiveApplicationResult[], reloadFailure?: string} // reloadFailure on these
// mutation replies explains a failed or unconfirmed reload after the change was saved. It is
// absent when no reload was needed and contains no config value or file path.
// Every change reply that carries `server` carries in it the status
// the daemon last recorded and no plugin verdict, which only mcp.server.list and mcp.server.read
// read. A server a provider's policy keeps out at the binding's scope is refused with
// mcp.server.blockedByPolicy and nothing is written, its `providerFailureDetail` the provider's own
// words where its own command refused the server. On writes, mcp.server.configInvalid,
// mcp.server.configFileInvalid and provider.unavailable also carry data.fields.providerFailureDetail
// when the provider itself refused. A local failure carries no provider words.
//   mcp.server.delete      McpWritableBindingRef & {clientIdempotencyKey: string} → {applied:
// McpApplicationGrade, liveResults?: McpLiveApplicationResult[], reloadFailure?: string} //
// removing a Codex local server removes its encrypted declaration and binding row.
// removing any server removes every approval
// rule over its tools from the provider's file that holds it, in the same transaction; removing
// the last binding, at any scope on either provider, that names a signed-in server's address signs
// that server out once the delete lands, as mcp.server.signOut does, and a delete leaving another
// binding at that address keeps the sign-in; a credential store that refuses the removal refuses
// nothing: the sign-out stays owed and is retried at the next start and at each later sign-in or
// sign-out
//   mcp.server.enabled.update        McpServerBindingRef & {clientIdempotencyKey: string, enabled:
// boolean, projectRoot?: string, place?: WslPlace} → {server: McpServerInventoryEntry, applied:
// McpApplicationGrade, liveResults?: McpLiveApplicationResult[], reloadFailure?: string} //
// projectRoot required on a
// `connector` or `managed` binding and refused on every other, with `place`, the WSL 2 distribution
// the root is in, its path in Linux form there. Where the provider keeps a project's switch of the
// person's servers (Claude Code), a switch for a project — that root, or the root a `project` or
// `local` binding is declared at — is the provider's own, written to its config and read back
// (`disabledMcpServers` in the person's `~/.claude.json`), refused `provider.unavailable` where it
// did not land; elsewhere a `connector` or `managed` switch is the daemon's own for that one
// project, kept under the project at that root so it follows the project's folder, and a root no
// attached project is at is refused `project.notFound`. On for runs commits as nextRun.
// Each affected live leg reports whether it confirmed the switch. A leg waiting for relaunch
// counts as failed. Only a nonempty set of all applied results upgrades the grade to liveReconcile.
// An exact retry reads the saved grade and results without sending another toggle.
//   mcp.toolOverride.update   McpServerBindingRef & {clientIdempotencyKey: string, override:
// McpToolOverride} → {server: McpServerInventoryEntry, applied: McpToolOverrideApplication,
// reloadFailure?: string}
//   mcp.toolOverride.clear McpServerBindingRef & {clientIdempotencyKey: string, toolName: string,
// facet: McpToolOverrideFacet} → {server: McpServerInventoryEntry, applied:
// McpToolOverrideApplication, reloadFailure?: string} // clears one facet to the server's own
// value (a Codex facet restored from the binding's baseline) and leaves the tool's other facets
// set. Clearing a tool's last set facet drops its override row. The reply gives only the cleared
// facet's grade.
//   mcp.server.signIn        McpServerBindingRef & {clientIdempotencyKey: string, observedSignIn?: Sha256Hex} →
// {authorizationUrl?: string} // starts the daemon's own sign-in for that server, whatever kind of
// server it is, and returns the address of the sign-in page for the client to open; it reads the
// whole address the binding's entry declares, through the provider's driver, on every sign-in and
// sign-out, so a changed variable takes effect at the next press; a new
// mcp.server.signIn on a server whose sign-in is still waiting ends that wait and starts the next
// attempt; a binding no provider lists is refused first, as mcp.server.read above says, a
// connector included; next, a binding whose sign-in settings name an address for its authorization
// server's metadata that does not parse is refused mcp.server.signInUnsupported with
// `data.fields.reason` `metadataAddressUnreadable`, and one that is not an `https:` address with
// `metadataAddressNotHttps`, before a
// connector, a WebSocket server or a program is refused, the entry is read, the owner's secret is
// read or the administrator's helper runs; a binding or server no sign-in the daemon or a provider
// can run reaches is refused with mcp.server.signInUnsupported, its `data.fields.reason`
// (McpServerSignInUnsupportedReason) naming which cause: a binding not reached at an address
// (`notReachedAtAddress`), an address its entry declares that still names a variable with no value
// or is not a web address (`addressUnreadable`), a server that publishes no sign-in route
// (`noSignInRoute`: no protected-resource or authorization-server metadata, or metadata the daemon
// cannot read), metadata naming no endpoint or flow the daemon's client can use
// (`unusableMetadata`), an authorization server that does not list S256 (`noS256Challenge`) or a
// server that does not admit the daemon's own client (`noProviderFlow`) where no provider's own
// client signs in, or an owner-issued client whose callback the daemon cannot serve
// (`ownerCallbackUnserved`), such as one not on loopback, where no provider's own client signs in;
// a server a provider's policy keeps out of every session it can join is refused with
// mcp.server.blockedByPolicy before any request leaves the daemon, while a server kept out of one
// project or one account only still signs in;
// mcp.server.signInFailed is LAUNCH-phase only — a failure to start the sign-in (discovery,
// registration, or a provider's own sign-in that did not finish before it named the address the
// browser opens; a provider's flow failing first answers the provider's own code, such as
// provider.unavailable for its process ending, and a fault of the daemon's own
// system.internalError) — and an async completion failure arrives as
// mcp.server.signIn.completed outcome: 'failure' on the mcp.subscribe stream, never a late
// JSON-RPC error (Spec-024 §OAuth Orchestration). Its idempotency receipt persists the
// acknowledgment with authorizationUrl STRUCTURALLY OMITTED (single-use PKCE-bearing launch
// material is never durable — Plan-022 I-022-1), so an identical-key retry returns a saved
// acknowledgment with no URL: the sign-in already started, completion arrives as the event, and a
// caller that never received the URL starts a new sign-in under a fresh key
//   mcp.server.signOut       McpServerBindingRef & {clientIdempotencyKey: string, observedSignIn?: Sha256Hex} →
// EmptyPayload // A native sign-out removes the stored grant from the selected provider
// account for this server. A configured bearer credential can report isSignedIn without
// canSignOut because logout only removes stored grants. A shared sign-out removes the
// daemon's refresh token, any proof-of-possession key and the access tokens for this
// server. Every binding using that grant receives its changed status on mcp.subscribe.
// A shared grant follows the complete address. When policy or an unreadable address
// prevents resolution, the last declared address can still identify the held grant.
// A resolved different address never inherits it. A missing flow or target is refused
// with mcp.server.signInUnsupported. A credential store that refuses removal returns
// mcp.server.signOutFailed and the grant remains in use.
// Both commands compare the displayed owner and target before dispatch. For sign-in,
// Claude Code entries use the complete declared URL before variable expansion.
// Codex entries use the endpoint the selected account reported. Neither comparison
// exposes the URL or depends on grants held for other servers.
// A missing account decision, changed native account, route or endpoint is refused with
// mcp.server.configUnreadable. The comparison grants no authority. Direct commands
// without a displayed entry resolve the owner and target at invocation.
//   mcp.server.reconnect         McpServerBindingRef & {sessionId?: SessionId, bindingId?: string}
// → {legs: McpServerLegStatus[]} // operational: restarts the binding's live provider leg(s),
// LEG-ADDRESSABLE — exactly one leg when bindingId is given (with sessionId, both must name the
// same leg), every live leg of one session when only sessionId is given, every live leg otherwise;
// per-leg post-reconnect statuses, honest per leg; a server a provider's policy keeps out is
// refused with mcp.server.blockedByPolicy and no connection is opened again, its
// `providerFailureDetail` the provider's own words where its reconnect refused the server.
// Session operations (Spec-024 §A session's own tool servers), in the session.* namespace; none
// emits a governance event:
// `serverName` is the server's name in the session's own list, the name each provider starts the
// session's servers by.
//   session.mcpServer.subscribe   {sessionId} → {sessionId, servers, switchScope,
// hasProviderReported}: a live list of the session's servers, each row the server's name, status
// with its reason, whether it is on, and whether a session switch waits for the next turn — names
// and statuses only, never a config value; switchScope `session` where the switch is the
// session's own (Codex), `project` where it is the provider's per-project switch (Claude Code),
// whose rows are the provider's own report; hasProviderReported false while such a session has
// neither a live report nor a kept one, so an empty list reads as not read yet, and true for a
// session's own set, which is its answer
//   session.mcpServer.enabled.update {sessionId, serverName, enabled} // off stops the session
// offering that server's tools. `session`: narrows only, kept with the session, applied at the
// next turn and sent again after each resume; a new session starts with every server on.
// `project`: the provider's own switch, at once in the live process and in the person's config,
// which every later session of the project starts with; a config write that does not land puts
// the live process back and is refused `provider.unavailable` with the provider's words; in a chat,
// the chat's own, kept in the chat's record and sent to its live process, which its every later
// start takes; a server off for the app's runs is refused `mcp.server.notRunning`
//   mcp.resource.list {sessionId, serverName} → {sessionId, serverName, resources, complete}
// The daemon refuses the list if the server is off or unavailable. Each daemon listing
// carries origin {connectionId, registrationId}. Staging and retries need the original shared
// connection or the same live registration and declaration for a private copy. Only a resource
// the provider lists and reads itself omits origin.
// Scope applicability is per operation (Spec-024 §Configuration Mutation), never a blanket rule.
// upsertServer and removeServer take an McpWritableBindingRef, the three writable scopes, so a
// `plugin`, `connector` or `managed` binding is a schema-level rejection; setEnabled takes any
// McpServerBindingRef, and on a `plugin` binding it is the daemon's own switch and on a `connector`
// or `managed` one the daemon's own switch for its projectRoot, neither writing provider
// configuration. A Claude Code `user` or `plugin` binding's switch with no projectRoot is the
// daemon's own too, `On for runs`: off keeps the server out of every Claude Code session the app
// starts. A live process can take `mcp_toggle` only for its own declaration and only where
// the write stays in its isolated account home. A shared home requires a new process with
// launch exclusions. On the three writable scopes, upsertServer, removeServer and the remaining
// setEnabled operations write the provider's own configuration, each provider
// through its own mechanism:
// Claude Code adds with `claude mcp add-json <name> - --scope <scope>` and the entry on
// stdin. An update uses a guarded edit of the entry (`mcpServers` in `~/.claude.json`
// under Claude Code's own lock, the project's entry there for `local`, `<project>/.mcp.json` for
// `project`), read back with `claude mcp get`, and removes through `claude mcp remove --scope
// <scope>`. Before adding a Codex server at any scope, the driver checks its name
// with `codex mcp add` in an isolated home using only an inert stdio command.
// Codex `user` writes through one `config/batchWrite` of
// field-granular key paths under the version the daemon read before it, then
// `config/mcpServer/reload`; Codex `project` is a format-preserving edit of
// `<project>/.codex/config.toml` written to a temporary file and renamed into place only while the
// file still hashes to what the daemon last read (else mcp.server.configWriteConflict), then read
// back with `config/read` and reloaded with `config/mcpServer/reload`. Codex `local` is stored
// encrypted in the daemon's binding row (nextRun), with its key in the credential store.
// The entry is supplied only to app sessions in that project. Neither Codex file changes,
// and the same name may appear in other scopes or projects.
// Overrides, mcp.server.signIn, mcp.server.signOut and reconnect address any binding.
// One mcp.registry.search result, read from the registry's own record. Untrusted data: it fills the
// add form and nothing else. A value written as a template keeps its parts and variables; no
// default, no variable's own value or default, and no header's or environment variable's value
// without a placeholder is copied.
interface McpRegistryServer {
  name: string;
  title?: string;
  description: string;
  version: string;
  packages?: Array<{
    registryType: string;
    identifier: string;
    version?: string;
    runtimeHint?: string;
    runtimeArguments?: McpRegistryArgument[];
    packageArguments?: McpRegistryArgument[];
  }>; // runs as a package
  remotes?: Array<{
    type: string;
    url: McpRegistryTemplate; // a plain address is one text part; the form fills each variable
    headers?: McpRegistryInput[];
  }>; // reached at an address
  environmentVariables: McpRegistryInput[];
}

// A value as the registry writes it, split into its parts in order. `ai.admux/admux`'s header
// value `Bearer {api_key}` is {parts: [{kind: "text", text: "Bearer "}, {kind: "variable", name:
// "api_key"}], variables: [{name: "api_key", isRequired: true, isSecret: true, ...}]}. A
// placeholder that names no declared variable stays in its fixed text, and an empty value has no
// parts.
interface McpRegistryTemplate {
  parts: Array<
    { kind: "text"; text: string; name?: never } | { kind: "variable"; name: string; text?: never }
  >;
  variables: McpRegistryVariable[]; // each declared variable the parts name, once
}

// A variable a template names, which the person fills; never its own value or default.
interface McpRegistryVariable {
  name: string;
  description?: string;
  isRequired: boolean;
  isSecret: boolean;
  choices?: string[]; // the values to pick from, in the registry's order
}

// What a registry server asks the person to fill: an environment variable or a header.
interface McpRegistryInput {
  name: string;
  description?: string;
  isRequired: boolean;
  isSecret: boolean;
  choices?: string[];
  template?: McpRegistryTemplate; // absent: the person types the whole value
}

// A package's command-line argument, tagged on `type` as the registry tags it.
type McpRegistryArgument =
  | ({ type: "positional"; valueHint?: string } & McpRegistryArgumentMembers) // the value alone
  | ({ type: "named"; name: string } & McpRegistryArgumentMembers); // the flag, dashes included

interface McpRegistryArgumentMembers {
  value?: McpRegistryTemplate; // fixed text or a template; absent: the person's to give
  description?: string;
  isRequired: boolean;
  isSecret: boolean; // a secret one carries no fixed value
  choices?: string[];
}

// ---- The status notice and the event payload mirror (Spec-005 §MCP Governance) ----
// Each embeds the PATH-FREE binding identity via intersection with McpServerBindingAuditRef
// (provider, scope, serverName) and serverBindingId, which places it on its row.
// Neither includes the raw scopeRef (see the audit-ref comment above). A
// status change is a live notice on mcp.subscribe and is written to no log; a settled sign-in is a
// durable row, and Spec-024 forbids filesystem paths in both.
type McpServerStatusChangedNotice = McpServerBindingAuditRef & {
  type: "mcp.server.status.changed";
  serverBindingId: McpServerBindingId; // places the notice on its mcp.server.list row
  // "sessionFeed": the leg's own status before and now, so a page updates that leg's line; "sessionEnded": the aggregate before the leg left and over the legs that remain; "machineProbe": the probe's own reading before and now
  previousStatus: McpServerStatus;
  status: McpServerStatus;
  failureReason?: string; // sanitized
  // a session's own feed, a session's leg leaving the binding (retired, now serving the server from another binding, or with the server switched off for it), or the daemon's probe of a server no session runs
  origin: "sessionFeed" | "sessionEnded" | "machineProbe";
  // REQUIRED for origins "sessionFeed" and "sessionEnded", the session whose feed saw it or whose leg left; ABSENT for "machineProbe"
  sessionId?: SessionId;
  // REQUIRED for origin "sessionFeed", the instant of the reading that changed the leg's status; ABSENT otherwise. The list's legs[].observedAt is the leg's newest reading, so it may be newer than the last notice's while the status agrees
  observedAt?: string;
  bindingId?: string; // REQUIRED for origins "sessionFeed" and "sessionEnded" — the Plan-003 runtime-binding leg key (opaque daemon-minted id), attributing the transition to its legs[] entry when one binding backs several legs in the same session; on "sessionEnded" the leg that left, `status` then the aggregate over the legs that remain, so the page drops that leg and reads nothing again; ABSENT for "machineProbe" (no leg observed). The Rust type holds the conditionality (a type where the arms allow, else a garde check)
};
type McpServerSignInCompletedPayload = McpServerBindingAuditRef & {
  serverBindingId: McpServerBindingId;
  clientIdempotencyKey: string; // the key of the sign-in press being settled
  outcome: "success" | "failure"; // 'failure' IS the asynchronous completion-failure channel (Spec-024 §OAuth Orchestration — launch failures are errors, completion failures are events)
  failureReason?: string; // sanitized — never tokens, authorization codes, or URLs with embedded secrets
  initiatingSessionId?: SessionId;
};
```
