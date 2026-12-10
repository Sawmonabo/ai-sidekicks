# Provider Driver Capability Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

```ts
// NO `outputSpeedState` MEMBER. This is the driver-constructed RETURN of `createSession`, a
// one-time value, while the provider's declared speed state changes over the binding's life:
// Codex declares it on establishment and again on its settings-changed notification, and Claude
// Code reports it on its `initialize` reply and again on each session handshake. A member here
// would be a snapshot the next declaration makes stale, so the observation is binding-held state
// instead; see `ProviderOutputSpeedState` below
// (`crates/sidekicks-contracts/src/provider/driver/output_speed.rs`).
interface ProviderSessionHandle {
  providerSessionId: string;
  resumeHandle: string;
}

// The provider's own report — never a probe of its own and never synthesized from the request. IT
// IS BINDING-HELD DRIVER-SESSION STATE, NOT A SPAWN RETURN. The provider declares it from the start
// of a live binding and again whenever it changes: on Codex the establishment reply and the
// settings-changed notification, on Claude Code the `initialize` reply before any turn and the
// session handshake after it, so no synthetic turn is ever spent to obtain it. The driver records
// each declaration against the binding as it arrives and holds the latest for the binding's life —
// the same held-state shape `listProviderCommands` already uses — so a live binding carries an
// observation from spawn or establishment onward. A binding that is not live HAS NO OBSERVATION,
// and every reader of it is absent-until-observed rather than defaulted. READ AND DISCARDED WITH
// THE SESSION: it is deliberately NOT written to `runtime_bindings.spawn_config`, which records
// what was REQUESTED so a resume can re-realize it, and not to `agents.output_speed`, which records
// the person's accepted choice. Persisting an observation into either would create a second, staler
// record of a fact the live session already holds — and would make a mode that stopped being
// available look accepted after a restart. It reaches clients as a LIVE-SCOPED projection on
// `AgentSubscribeResponse.agents[]`, present only while the binding it was read on is live.
//
// `declared` is carried VERBATIM and is deliberately not narrowed to `outputSpeedLevels`: that
// vocabulary bounds what a caller may REQUEST, while this is what the provider REPORTED, and a
// provider that returns a level the vocabulary does not list is reporting a real state under
// version skew — coercing it to `off` would fabricate exactly the false reading this member exists
// to prevent. `reason` is the provider's own explanation, present only where the provider supplied
// one; its absence means the provider gave no reason, never that there was none. Both strings are
// provider-authored and `FreeFormText<MAX>`-bounded per the head of provider-driver-payloads.md
// §Plan-003.
interface ProviderOutputSpeedState {
  declared: string;
  reason?: string;
}

// One model row, mirrored from the provider's own list in its order and words (Claude Code's
// `list_models`, which keeps the rows it grays; Codex's `model/list`).
interface ProviderModel {
  id: string;
  name: string;
  capabilities: string[];
  // The provider's own reason, as sent, where it lists the model as unusable for this account; the
  // row stays in the list, grayed with that reason. Absent on a usable row.
  unavailableReason?: string;
  // Per-model reasoning-effort levels, in the provider's order — the lists differ per model WITHIN
  // one provider, so there is no provider-wide list (Spec-004 §Provider Parameter Vocabularies).
  // `value` is the level as the provider sends it; `word` is the shared lowercase word the driver's
  // effort map gives it (`xhigh` reads `extra high`), or the value as sent where the map has none.
  // Absent = the model exposes no effort selection, and the composer draws no Effort row.
  effortLevels?: Array<{ value: string; word: string }>;
  // Per-model output-speed vocabulary where the provider publishes one on its catalog read —
  // Codex's service-tier ids, copied verbatim (Spec-004 §The output-speed axis); absent = the model
  // exposes no speed selection. A provider that publishes no per-model set (Claude Code) has its
  // set as a fixed fact of its driver, served on the provider read (`provider.list`).
  outputSpeedLevels?: string[];
  // Whether the model has a fast output mode, as its provider reports it (Claude Code's
  // `supportsFastMode`, the Codex tier its catalog names `Fast`). Required so a missing reading
  // never looks like "no fast mode".
  fast: boolean;
  // Whether this row is the model's larger window, offered beside its default row; the driver fills
  // it from the provider (Codex's catalog `max_context_window`, Claude Code's `[1m]` mark on the
  // model id). On Codex the row's `contextWindow` is the figure a pick of it records; a Claude
  // larger row is picked by its own id.
  largerWindow: boolean;
  // The provider's own catalog marks this model as the one a new session starts on; at most one row.
  isDefault: boolean;
  // The window in tokens as the provider reports it; absent until a reading arrives, never filled
  // from a table or a default.
  contextWindow?: number;
}

interface ProviderMode {
  id: string;
  name: string;
}

// Effective sandbox/permission posture (shape owned by Spec-004, policy semantics by Spec-010
// §Required Behavior). Referenced by RunStateChangeEvent.executionPosture? (the agent.run.running
// audit stamp) and by CreateSessionParams/StartRunParams (the spawn/turn carriers). This is what a
// DRIVER APPLIES, not what a person chooses: a person chooses one of the five permission levels,
// the posture carries that level verbatim as its `mode` (`PermissionLevel` in
// api-payload-contracts.md §Shared Enums), and each driver resolves it into the filesystem
// composition below against its own provider's modes, per Spec-010 §Required Behavior. The
// level-to-provider-mode realization is each driver's, recorded per driver in Spec-010 §Required
// Behavior; no table here restates it, and the posture carries no vocabulary of its own beside the
// level.
type ExecutionPosture = {
  // the session's permission level (api-payload-contracts.md §Shared Enums) — the only posture
  // vocabulary in the product (Spec-010 §Required Behavior)
  mode: PermissionLevel;
  writableRoots: string[];
  // a plain reference naming the credential deny list the daemon handed the provider — REQUIRED on
  // every run. The provider's own rule enforces the list (Claude Code's deny rules hold in every
  // permission mode; Codex's filesystem denies hold wherever its sandbox runs, which Full Access
  // does not) (Spec-010 §Required Behavior).
  credentialPolicyRef: string;
};

// Daemon-curated callback tool exposed into a session (authorization semantics Spec-010). Mirrors
// the function-form provider tool shape (name + description + JSON-Schema input) — served on the
// daemon's shared `sidekicks` MCP tool server through one entry per session (Claude Code an
// in-process server named in `initialize`'s `sdkMcpServers`, Codex a `url` entry in the
// conversation's `mcp_servers` at `thread/start`), never Codex `dynamicTools`; Claude Code surfaces
// the tools as `mcp__sidekicks__<tool>` and Codex as `mcp__sidekicks.<tool>`. Every invocation
// flows through the daemon's approval pipeline and lands as an ordinary `toolActivity` row
// (Spec-005). Daemon-constructed and daemon-trusted — never provider output.
interface SessionCallbackTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>; // JSON Schema for the tool's arguments
}

// Callback-tool dispatch seam (Plan-003 T1.7 / T3.15 leg 3). The daemon injects
// `onCallbackToolCall` at spawn (CreateSessionParams in provider-driver-payloads.md); when the
// provider calls a callback tool (a tool call on the daemon's shared MCP tool server `sidekicks`,
// from any provider), the `sidekicks` tool route — the one producer of a `CallbackToolInvocation` —
// checks the call's arguments against the tool's input schema, builds the invocation, invokes the
// injected dispatcher, and answers the provider with the `CallbackToolResult`; a driver only says
// whether the registry is served. No invocation is left unanswered, no approval bypass invented.
// The daemon-side dispatcher is Plan-003's callback-tool host
// (`crates/sidekicks-provider/src/callback_tools/host.rs`), routing every invocation through
// Plan-009's approval pipeline by the daemon's own approval service — the daemon's in-process call
// that creates an approval request, which it raises from a provider callback and no client calls
// (CP-003-5 covers driver-host permission callbacks) — Plan-003 authors no Plan-009 symbols — and
// landing the outcome as an ordinary `toolActivity` row. `CallbackToolInvocation` is built by the
// route from untrusted provider output; `CallbackToolResult` is daemon-constructed and trusted.
// Fail-closed availability: exposure is keyed on the daemon's approval service, not on any wire
// registration. While that service is not running, spawn WITHHOLDS the callbackTools registry
// (tools not exposed) and the host's runtime backstop answers any stray invocation `denied` + a
// DriverDiagnosticRecord — never `completed` without the approval service, never unanswered; the
// allow path opens once Plan-009's approval service runs (CP-003-5).
interface CallbackToolInvocation {
  // untrusted provider output — `FreeFormText<MAX>`-bounded (the trust-boundary header's string
  // enumeration); resolved against the session's registered SessionCallbackTool set, and an UNKNOWN
  // name answers `failed` without dispatch
  toolName: string;
  // validated against the registered tool's inputSchema BEFORE any Cedar round-trip —
  // schema-invalid arguments answer `failed` without dispatch, so malformed provider output never
  // reaches the approval pipeline
  arguments: Record<string, unknown>;
  // untrusted provider correlation id — `FreeFormText<MAX>`-bounded, copied verbatim onto the
  // answered result (tool-event pairing is exact-string match)
  toolCallId: string;
  sessionId: SessionId;
  runId: RunId;
}
type CallbackToolResult =
  | { status: "completed"; output?: unknown; error?: never }
  | { status: "denied"; output?: never; error?: string }
  | { status: "failed"; output?: never; error?: string };

// MCP server-status producer seam (Plan-003 T1.7 / T3.13). Producer-only: the daemon injects
// `onMcpServerStatus` at spawn (CreateSessionParams in provider-driver-payloads.md); the driver
// emits the per-session MCP SERVER inventory (name + status) at init plus status-change updates
// through it — never an untyped record. Servers only, never a per-server tool-list assumption
// (support is not visibility, Spec-004 §Per-Driver Capability Matrix). Driver telemetry surface:
// nothing is persisted, so no table is created. The consumer is Plan-022's status normalizer
// (Spec-024 — mcp-governance-payloads.md §Plan-022 — MCP Governance Contract Surfaces); consumer
// semantics live there.
type McpServerStatus = "unknown" | "starting" | "connected" | "needsAuth" | "failed";
// Driver-emitted shape: serverName + status ONLY. The driver NEVER supplies leg identity — the
// daemon pre-binds the injected producer closure to the leg at spawn (sessionId + the store-minted
// bindingId, pre-minted before the spawn per the relaunch write-seam pattern), so a driver cannot
// misattribute — or spoof — another leg's rows, and the init census emitted DURING createSession
// needs no id the driver does not have. `serverName` is untrusted provider/CLI output —
// `FreeFormText<MAX>`- bounded at the driver normalization seam (the string enumeration at the head
// of provider-driver-payloads.md) before it reaches the producer.
interface McpServerStatusEmission {
  serverName: string;
  status: McpServerStatus;
}
// Daemon-stamped consumer-facing record (what the Plan-022 status normalizer reads): the pre-bound
// producer closure stamps the leg identity onto every emission.
interface McpServerStatusUpdate {
  sessionId: SessionId;
  // leg key — daemon-stamped from the injection context, never driver-supplied; run→bindings is
  // 1:many (a posture relaunch mints a new binding for the same run), so statuses key per (binding,
  // server): a relaunched leg's fresh census supersedes its OWN predecessor without clobbering a
  // concurrent live leg's rows
  bindingId: string;
  serverName: string;
  status: McpServerStatus;
}
type McpServerStatusProducer = (emission: McpServerStatusEmission) => void;

// Provider-native in-session subagent policy (orchestration semantics Spec-014). Single-supervisor
// invariant: the daemon is the only cross-session supervisor — provider subagents run in-session
// only, their usage aggregates into the run's own budgets, and their tool calls flow through the
// same approval pipeline. `helpersAtOnce` is the person's `Helpers at once` for that provider:
// absent, the default, is no limit, and the daemon lifts the provider's own built-in limit; `0`
// is the `disabled` arm, and the daemon withholds the provider's helper tool; any other number N is
// passed as Codex's own limit, `features.multi_agent_v2.max_concurrent_threads_per_session` set to
// N + 1, because Codex counts the lead among those threads (its helper limit is that setting minus
// one). On Claude Code the daemon lifts Claude Code's own helper caps for every process a session
// starts (`CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` and `CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH` at
// their largest value) and applies the limit itself: its pre-tool hook on the Agent and
// `SendMessage` tools holds a new helper's start, or a message that would wake a finished helper,
// while N of that session's helpers run, and lets it go when one finishes. A one-turn copy of the
// session answers that hook through the same count, so its helpers count with the session's own
// and its slots are given back when its process ends. There is no ceiling of the app's own, and
// nothing bounds how deep helpers nest (Spec-004 §Parity Capability Mechanism Grades; Spec-014
// §Provider-Native Subagents).
type SubagentPolicy =
  // Discriminated on `policy`: a disabled policy carries no limit or definitions —
  // "off but configured" is unrepresentable; the daemon sends the full arm on enable.
  | { policy: "disabled" }
  // The limit is OPTIONAL and is the person's own; the daemon sets no concurrency ceiling of its
  // own and no depth. Where the provider refuses a level its refusal is shown in the provider's
  // words. A driver passes the limit through as it stands and clamps nothing — a driver-side
  // ceiling would refuse what neither the person nor the provider bounded
  // (Spec-014 §Provider-Native Subagents).
  | {
      policy: "enabled";
      helpersAtOnce?: number;
      definitions: SubagentDefinition[];
    };

// Unified per-subagent definition the driver maps onto its provider form (Claude Code's `agents`
// map; Codex role files). Members past `name`, `prompt` and `description` are optional — each leg
// maps what its provider supports and ignores the rest (tolerant mapping, graded on the matrix).
// `maxTurns` is the definition's turn cap, and no driver passes it to its provider (Claude Code gets
// no `maxTurns`): the daemon counts each helper's turns itself on every provider and, at the cap,
// its pre-tool hook denies the helper's next call, so the helper writes its report and its turn
// ends `agent.turn.interrupted` with cause `stepLimit`, the report kept and the run resting
// `interrupted` until a send continues it (Spec-026).
interface SubagentDefinition {
  name: string;
  prompt: string;
  description: string;
  model?: string;
  tools?: string[];
  effort?: string;
  maxTurns?: number;
}

// The daemon's own gate on what it asks a driver to do. No client reads these flags: a screen draws
// a control from the provider read (`provider.list`), the model rows and the session's provider
// state, and a control a provider does not offer is simply not there.
interface DriverCapabilities {
  flags: Record<DriverCapabilityFlag, boolean>;
  // change-detection signal, not negotiation: recorded at daemon start, compared on each refresh to
  // invalidate capability snapshots; the daemon never version-gates behavior on it (Spec-004
  // §Default Behavior)
  contractVersion: string;
}

// Per-tool idempotency classification a tool declares (Spec-004 §Tool Metadata), shown per tool on
// Settings › MCP servers. A restart re-executes no call whatever its class
// (Spec-013 §In-Flight Receipts After A Restart).
type IdempotencyClass = "idempotent" | "compensable" | "manualReconcileOnly";

// The task handle a receipt keeps. A task-augmented MCP call carries a receiver-generated `taskId`
// (from the `CreateTaskResult` acceptance). It is no RPC payload: the daemon stores it on the
// receipt as `command_receipts.mcp_task_id` (bounded to 256 code points, non-empty, no NUL: the id
// is untrusted peer output, and the recorder refuses what the CHECK cannot see), with
// `mcp_task_generation` (`v1` or `v2`), `mcp_server_name` and `mcp_server_endpoint` (`stdio`, or
// `address:` and the lowercase hex SHA-256 of the server's address) set exactly when it is, so a
// resume reaches only the server that accepted the task. `backgrounded` marks a call moved to the
// background, whose result is owed one delivery, and `delivered` marks that delivery done. After a
// restart the handle is what resumes the call (Spec-013 recovery): `tasks/get` to a terminal
// status, then the result (`tasks/result` on 2025-11-25, inline on 2026-07-28). A call with no
// handle is never run again; its run goes on, told the outcome is unknown (DDL in
// local-sqlite-schema.md §Queue and Intervention Tables).

// One shape, `ProviderToolMetadata` in `crates/sidekicks-contracts/src/provider/driver/tools.rs`.
// Its `idempotencyClass` takes a serde default, `manualReconcileOnly` (the conservative
// default per Spec-004 §idempotencyClass), so a driver that declares no class is read as that
// class and is no contract violation; the generated TypeScript, shown here, has the field
// required, so no undeclared value reaches the NOT NULL `driver_tools.idempotency_class` column.
interface ProviderToolMetadata {
  name: string;
  idempotencyClass: IdempotencyClass;
  description?: string;
}

// CLI-version report: two facts. `rawVersion` is the verbatim provider-printed version string,
// always present (untrusted provider output on the nominal `GetCapabilitiesResult` return — bounded
// at the Plan-003 write seam like `contractVersion`, not the contract-check trust boundary);
// `parsedVersion` is the driver-parsed MAJOR.MINOR.PATCH, present only when the printed version
// parses. Nothing writes `"unknown"` as a version. Every version runs, parsed or not; nothing
// refuses on it. Both values are read from the version the SPAWNED process reports in-band, not
// from a launcher symlink.
interface DriverCliVersionReport {
  rawVersion: string;
  parsedVersion?: string;
}

// No driver method checks a sign-in, and nothing checks one before a session starts: a start runs,
// and a real sign-in failure arrives as the provider's own refusal. What an account's health says
// of its sign-in comes from the provider's limits read of that account's home, a plain Rust value
// (`ProviderObservation` in `crates/sidekicks-provider/src/driver/contract/account.rs`) the account
// observer stores: the figures, a refusal in the answer, the sign-in gone, an answer outside the
// read's scope, or no answer. A read that could not answer stays apart from the credential's state
// and never refuses a start (Spec-004 §Required Behavior). Where Codex refuses a limits read, its
// driver asks `account/read` and reads the reply as its own `CodexAccountReading`
// (`crates/sidekicks-provider-codex/src/auth_status.rs`): signed out reads as the sign-in gone,
// signed in as a refusal in the answer, and a reply it cannot read as no answer. Mid-run
// credential expiry is a different surface: the provider's typed auth-failure signals map to
// RecoveryCondition 'reauthRequired'.

// Return type of `ProviderDriver.getCapabilities()`. Spec-004 §Tool Metadata semantically
// separates whole-driver capability flags from per-tool metadata; the wrapper keeps
// `DriverCapabilities` pure (flags + contractVersion only) while still carrying both
// surfaces in a single round-trip. Precedent: MCP separates `initialize`
// server capabilities from `tools/list`; LSP separates `ServerCapabilities` from
// registered tool surfaces. `cliVersion` is REQUIRED and always carries the printed version;
// its parsed form is present only where the version parses.
interface GetCapabilitiesResult {
  capabilities: DriverCapabilities;
  tools: ProviderToolMetadata[];
  cliVersion: DriverCliVersionReport;
  // Per-flag provenance of the reading above (Spec-004 §Required Behavior). `probed` means decided
  // against the installed build by a zero-turn probe whose negative control still refused; `static`
  // means declared from the driver's own per-driver table, which Spec-004 admits only where the
  // flag has no ADMISSIBLE probe -- zero-turn, non-mutating, and decisive at the consumed
  // granularity -- and requires the mechanism table to name the conjunct that fails. Sibling of
  // `cliVersion` for the same reason `cliVersion` is one: it is a property of THIS reading, not of
  // a capability, so `DriverCapabilities` stays pure (flags + contractVersion). ADDITIVE-OPTIONAL
  // and LIVE-SCOPED, not required — present and TOTAL over the flag set whenever the wrapper is a
  // live driver read; absent exactly when it was reconstructed by
  // `DriverCapabilitiesWriter.hydrate()` from the durable cache, which persists flag VALUES for
  // change detection and NOT provenance (so no column is minted, and a required member would be
  // unsatisfiable on that path). Absence therefore reads as "cache reconstruction", never as
  // "unknown provenance" — a consumer that needs provenance re-reads the driver. Daemon-side only,
  // like the whole wrapper: no client reads capability flags. The client-facing driver methods are
  // the method table in `crates/sidekicks-contracts/src/provider/driver/methods.rs`:
  // `provider.mode.list`, `provider.model.list` and `provider.command.list` (`{sessionId,
  // agentId}` → `ProviderCommandListResponse`, an agent's `/` list read once), registered under
  // Plan-005's CP-005-4, beside the session control `session.context.compact` in
  // `crates/sidekicks-contracts/src/session/controls/methods.rs`. Each reads the driver or acts on an
  // already-existing session, and none establishes, restores, starts, or tears a session down.
  // `interruptRun` and `applyIntervention` are the driver's internal calls, never on the client
  // table: a client interrupts only through `agent.run.intervene`, and a steer reaches a driver
  // only from the run queue. Every other operation in provider-driver-payloads.md is
  // daemon-internal, and the session's `/` list reaches a client as
  // `session.providerCommand.subscribe` (running-command-payloads.md §Running-Command Method
  // Registry).
  detectionSource?: Record<DriverCapabilityFlag, CapabilityDetectionSource>;
  // The output-speed axis's VALUE VOCABULARY for a driver whose provider publishes no per-model
  // set (Spec-004 §Provider Parameter Vocabularies + §The output-speed axis). WHERE the set is
  // published decides where it lives: the Codex catalog read publishes a tier list on each model
  // row, so that leg's set is `ProviderModel.outputSpeedLevels`, per model, and this member is
  // absent for it; the Claude leg's provider reports the mode's state but publishes no list of
  // modes, so its set is a FIXED FACT of the driver, declared once in its descriptor. Present iff
  // `capabilities.flags.outputSpeed` is `true` and the driver declares a fixed set. A mutation
  // validates against the model's own list where one is published, else this one; absent or
  // empty on both, the axis is unsettable for that model and an `agent.config.update` carrying
  // `outputSpeed` refuses fail-closed rather than forwarding an unvalidated value. A client reads
  // the same fixed set on the provider read, `provider.list`, beside the rest of the provider's
  // descriptor — its reader is a client control that must offer the choice set, the same reason
  // `ProviderModel.effortLevels` travels to the client that renders the effort selector. The
  // values themselves are the provider's own; this contract names none of them.
  //
  // PRESENT ON BOTH READ PATHS, and that is a consequence of being fixed rather than a second rule.
  // Because the fixed vocabulary is a property of the DRIVER, not of a reading, the wrapper carries
  // it identically whether it was built by a live `getCapabilities()` call or reconstructed by
  // `DriverCapabilitiesWriter.hydrate()` — the hydrating path re-derives it from the same
  // descriptor the live path reads, so nothing has to survive the durable cache. This is exactly
  // why it does NOT follow `detectionSource` into absence-on-hydrate: that member is a fact about
  // one reading and cannot be re-derived, while this one is a constant of the driver and always
  // can. Consequently the durable capability cache gains NO column, and Plan-013's fail-closed
  // refusal rule can never be triggered by the cache; the per-model set rides the live
  // `provider.model.list` read.
  outputSpeedLevels?: string[];
  // Each provider's BUILT-IN TOOLS, in the provider's own spelling — Claude Code: `Read`, `Edit`,
  // `Write`, `Bash`, `Glob`, `Grep`, `WebFetch`, `WebSearch`, `Agent`; Codex: `exec_command`,
  // `apply_patch`, `web_search` — the list an agent definition's tool allowlist picks from, beside
  // the daemon's callback tools and the MCP catalog. `Agent` is Claude Code's canonical name for
  // its spawn tool, whose alias `Task` is what its init frame shows. A FIXED FACT like
  // `outputSpeedLevels`, from the same descriptor, so it is present on both read paths and the
  // durable capability cache gains no column; a client reads it on the provider read,
  // `provider.list`, bounded there like `outputSpeedLevels`. The words a person reads for each tool
  // are the renderer's, never this list's.
  builtInTools: string[];
}

type CapabilityDetectionSource = "static" | "probed";
```
