# Workflow Builder And Runs Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

```ts
// ---- The builder, the catalog and the runs surface ----

// WorkflowDefinitionCreate — workflow.definition.create
// Where a create comes from, tagged on `kind`.
type WorkflowCreateOrigin =
  // A Save of the editor's new workflow; the create clears the new-workflow draft in its write.
  | { kind: "newWorkflowDraft" }
  // A file import; it clears no draft.
  | { kind: "fileImport" }
  // A Duplicate names the version it copies and clears no draft; the daemon names the copy the
  // first free `<name> copy`, `<name> copy 2` and on after the document's name, and its first
  // version keeps that version's package locks while the document holds that version's content.
  // A version not in the library is refused `workflow.version.notFound`.
  | { kind: "duplicate"; copiedVersionId: WorkflowVersionId };

interface WorkflowDefinitionCreateRequest {
  // A save from the Save panel, a Duplicate, and a file import all ride this one operation into the
  // one library, with no role check, told apart by `origin`; the name is the document's own, except
  // a Duplicate's, which the daemon names, and one another workflow holds is refused. A document
  // the daemon's re-check refuses answers `workflow.definition.refused`, carrying every finding
  // with the rule it breaks and the nodes it names. The authored body is the NODE-GRAPH DOCUMENT in
  // workflow-document-payloads.md: exactly one trigger node, the other nodes, and the edges between
  // them. There is no second, compiled form: the agent and human kinds are node kinds like any
  // other, and their executors call the existing run-admission, orchestration, approval and form
  // paths at run time.
  document: WorkflowDocument;
  origin: WorkflowCreateOrigin;
}

interface WorkflowCodePackageWarning {
  nodeId: WorkflowNodeId;
  detail: string;
}

interface WorkflowDefinitionCreateResponse {
  definitionId: WorkflowDefinitionId;
  versionNumber: number;
  // So a caller can pin the version it just authored without a follow-up read.
  contentHash: string; // BLAKE3 over RFC 8785 JCS canonicalization
  // The opaque server-minted reference to the just-authored version — the exact value
  // workflow.run.start accepts as `workflowVersionId`, so an author can start what it
  // just created without a follow-up read.
  workflowVersionId: string;
  packageWarnings: WorkflowCodePackageWarning[];
  createdAt: string;
}

// WorkflowDefinitionRead — workflow.definition.read
interface WorkflowDefinitionReadRequest {
  definitionId: WorkflowDefinitionId;
  version?: number; // Older versions retain name and layout. Only the latest has live pins and tags.
}
interface WorkflowDefinitionReadResponse {
  id: WorkflowDefinitionId;
  name: string;
  versionNumber: number;
  // The opaque server-minted reference to the returned version — the exact value
  // workflow.run.start accepts as `workflowVersionId`.
  workflowVersionId: string;
  packageWarnings: WorkflowCodePackageWarning[];
  contentHash: string;
  document: WorkflowDocument;
  // The workflow's own level, which every run of it uses and the builder's level pill reads.
  permissionLevel: PermissionLevel;
  // The browser the workflow's runs use in the background, which the builder's browser pill reads;
  // a new workflow reads `settingsDefault`.
  backgroundBrowser: "settingsDefault" | "sandboxed" | "notSandboxed";
  // The provider whose sandbox and shell the workflow's command steps run in; absent until one is
  // chosen.
  provider?: ProviderId;
  createdAt: string;
  // Only the latest saved webhook has live details. The inspector reads dates through
  // workflow.webhookListener.read. Last use requires creation and resets on rotation.
  webhookTokenCreatedAt?: string;
  webhookTokenLastUsedAt?: string;
  // Includes refusals before token creation. Queued calls keep their time and update
  // the displayed outcome on start, disable or refusal only while still the latest call.
  webhookLastFire?: {
    at: string;
    outcome:
      | "started"
      | "skipped"
      | "waiting"
      | "tokenMismatch"
      | "disabled"
      | "invalidBody"
      | "refused";
  };
  // When the workflow was deleted, absent while it is not. A deleted workflow still reads, as its
  // versions do through workflow.version.read, so the run filter names it by its real name and the
  // Builder opens the Workflows tab with `That workflow is not here.`;
  // `workflow.definition.notFound` means the definition was never created.
  deletedAt?: string;
}

// workflow.definition.update checks the expected version and refuses a stale save. A change
// to the document body or the package locks creates a new immutable version. An unchanged
// save returns the current version. Other clients can supply a complete replacement pin map.
interface WorkflowDefinitionUpdateRequest {
  definitionId: WorkflowDefinitionId;
  expectedVersionNumber: number;
  document: WorkflowDocument;
  // A draft save merges local pins and consumes the draft. A package retry must match the
  // saved document body and leaves the draft, pins and layout alone.
  builderSave?: "draft" | "retryPackages";
  // A restored draft keeps this source version through further edits. Unchanged Code steps reuse
  // that version's package locks.
  restoredVersionNumber?: number;
}
interface WorkflowDefinitionUpdateResponse {
  definitionId: WorkflowDefinitionId;
  versionNumber: number;
  workflowVersionId: string;
  contentHash: string;
  pinData: Record<string, WorkflowPinnedItem[]>;
  packageWarnings: WorkflowCodePackageWarning[];
  createdAt: string;
}

// WorkflowDefinitionDelete — workflow.definition.delete. A SOFT delete: the definition leaves the
// catalog and the runs that pinned its versions stay readable against those versions, which is why
// the response states how many runs that is — the confirm names the count before it acts, and it is
// not undoable.
interface WorkflowDefinitionDeleteRequest {
  definitionId: WorkflowDefinitionId;
}
interface WorkflowDefinitionDeleteResponse {
  definitionId: WorkflowDefinitionId;
  deleted: true;
  retainedRunCount: number;
}

// WorkflowDefinitionExport — workflow.definition.export. Writes the canonical file form of one
// version — the hashed body plus the optional non-hashed layout section, with each Code node's
// package lock — to the file the person picked with the platform's own save dialog. It is a SERVER
// operation rather than a client-side serialization of a version read, because the canonical bytes
// and their content hash are the store's own and a round trip in either direction must reproduce
// them exactly. The renderer never names a path and never holds the file's bytes: it sends the
// `FilePathRef` token `native.showSaveDialog` returned, and main's relay puts the path that token
// stands for in `filePath` before the request reaches the daemon (Preload Bridge Contract).
interface WorkflowDefinitionExportRequest {
  definitionId: WorkflowDefinitionId;
  version?: number; // omit for latest
  includeLayout?: boolean; // default true; the layout section is outside the hashed body either way
  filePath: string;
}
interface WorkflowDefinitionExportResponse {
  definitionId: WorkflowDefinitionId;
  versionNumber: number;
  contentHash: string;
}

// WorkflowDefinitionImport — workflow.definition.import. Reads the file the person picked with the
// platform's own open dialog — its `FilePathRef` token, which main's relay puts in `filePath` as
// the path it stands for — parses it, and submits it through the ORDINARY create path with the
// ordinary validation, all or nothing, answering as workflow.definition.create does, into the one
// library. A tool binding with an approval setting and an unknown top-level key are each refused as
// parse errors naming the field. A file whose schema version the daemon does not know is refused
// with `workflow.definition.importSchemaUnknown`. A Code node keeps the package lock the file
// carries, and one without a lock is locked on import, or kept with `Packages not locked` where the
// lock cannot be made. A document with no layout section is laid out deterministically on open, so
// an imported file is never unopenable.
// The definition reply including layout and warnings, and codeLocks separately, each fit 7 MiB.
// Oversize imports return request.paramsInvalid. Oversize generated locks leave Packages not locked.
interface WorkflowDefinitionImportRequest {
  filePath: string;
}

// WorkflowEnabledUpdate — workflow.enabled.update. Arms or disarms EVERY trigger one workflow
// declares; there is no per-trigger arming, because a workflow is enabled or it is not. A workflow
// with no trigger that can arm cannot be enabled and the operation REFUSES with
// `workflow.trigger.unarmable`, saying which trigger could not arm, rather than accepting and
// leaving a toggle that reads on while nothing fires.
interface WorkflowEnabledUpdateRequest {
  definitionId: WorkflowDefinitionId;
  enabled: boolean;
}
interface WorkflowEnabledUpdateResponse {
  definitionId: WorkflowDefinitionId;
  enabled: boolean;
  // How many of the definition's triggers are armed now. Zero on a disarm; on an arm it equals the
  // triggers the definition declares, since a partial arm refuses instead.
  armedTriggerCount: number;
}

// WorkflowRunList — workflow.run.list. The runs enumeration, with the filters the runs table
// narrows on — workflow, status, trigger, and a date range — and one narrowing beside them: the
// version scope the Versions panel's Show runs hands in, which the table draws as one removable
// chip, never keeps, and Clear filters clears. Filters narrow the TABLE alone — whatever stands
// above it is unfiltered, which is why the runs that need someone are workflow.run.attention.list,
// a separate read rather than a filtered slice of this one.
interface WorkflowRunListRequest {
  sessionId?: SessionId; // restrict the list to runs in this session
  definitionId?: WorkflowDefinitionId;
  // The version scope Show runs hands in: only runs pinned to this version. Sent only with
  // `definitionId`, which Show runs sets to the same workflow.
  workflowVersionId?: string;
  status?: [WorkflowRunStatus, ...WorkflowRunStatus[]];
  triggerKind?: [WorkflowTriggerKind, ...WorkflowTriggerKind[]]; // the trigger filter
  startedAfter?: string;
  startedBefore?: string;
  limit?: number;
  cursor?: string;
}
// One row of the runs table, in the order the row reads it. A row carries no version: the pinned version
// is read in the header of the run's own page. Only a waiting run names the kind of wait, so a wait on a
// person, a spent provider account and a timer read apart. A timer always carries `resumeAt`.
// An account wait carries it when the provider gives the reset time and the run can wait that long.
type WorkflowRunSummary = {
  workflowRunId: WorkflowRunId;
  // The session the run lives in: the chat that started it, or the one session the workflow owns for a
  // run nobody started from a chat. The row opens it.
  sessionId: SessionId;
  definitionId: WorkflowDefinitionId;
  definitionName: string;
  mode: WorkflowRunMode;
  triggerKind: WorkflowTriggerKind; // the trigger column reads it
  startedBy: WorkflowStartedBy;
  startedAt: string;
  durationMs?: number; // present once the run has ended; absent while it is `new`, `running` or `waiting` and on a `failed` or `stopped` run parked on its step
  stepCount: number;
  // Where the run is and what it is doing, present only while the run is going: the live step's place in
  // the run (1-based, never past `total`) and its name. It goes back to the finished step count when the
  // run ends, so the row never grows a second line.
  liveStep?: { index: number; total: number; nodeName: string };
  // Present only where a provider was billed, carrying the account that paid. A row that was never billed
  // carries none, and reads `$0.00` with no account.
  cost?: WorkflowCost;
  // Whether the person marked the run Keep, which the row shows as a mark and `Delete runs older than…`
  // leaves.
  keep: boolean;
  summary?: string; // the run's own summary line, which a `Write a summary` step writes; absent until one does
} & (
  | { status: "waiting"; waitCause: "account"; resumeAt?: string }
  | { status: "waiting"; waitCause: "timer"; resumeAt: string }
  | { status: "waiting"; waitCause: Exclude<WorkflowWaitCause, "account" | "timer"> }
  | { status: Exclude<WorkflowRunStatus, "waiting"> }
);
interface WorkflowRunListResponse {
  runs: WorkflowRunSummary[]; // one page; each run is listed once across pages
  // How many runs the request's filters match, so the tab's count reads right on first paint; never
  // fewer than the page holds.
  totalCount: number;
  nextCursor?: string;
}

// WorkflowVersionList — workflow.version.list. The chain one run's pinned version belongs to,
// addressed BY THAT VERSION ID rather than by the definition: a run pins its version, and a run whose
// definition was deleted still opens, so the read must work from the only handle such a run holds.
interface WorkflowVersionListRequest {
  workflowVersionId: string;
}
interface WorkflowVersionListResponse {
  definitionId: WorkflowDefinitionId;
  // Oldest first, never empty. Every version the chain holds, each addressable by
  // `workflow.version.read`.
  versions: Array<{
    workflowVersionId: string;
    versionNumber: number;
    contentHash: string;
    createdAt: string;
    // The agent’s name at save time remains readable even after its session is purged.
    savedBy: { kind: "user" } | { kind: "agent"; agentId: AgentId; name: ToolName };
    // How many nodes and edges this version changed over the one before it, counted over the hashed
    // body only, so a moved node never counts. Absent on the first version.
    changesFromPrevious?: {
      nodesAdded: number;
      nodesRemoved: number;
      nodesChanged: number;
      edgesAdded: number;
      edgesRemoved: number;
    };
  }>;
}

// WorkflowStepRead — workflow.step.read. One step's input, output or log, by ref, paged and
// redacted. Every resolved secret value is added to the run's redaction set BEFORE the first log
// line is written, so redaction is a property of what was stored rather than of this read.
interface WorkflowStepReadRequest extends WorkflowStepKey {
  which: "input" | "output" | "log";
  limit?: number;
  cursor?: string;
}
interface WorkflowStepReadResponse {
  nodeId: WorkflowNodeId;
  executionIndex: number;
  which: "input" | "output" | "log";
  payload: WorkflowPayloadRef;
  nextCursor?: string;
}

// WorkflowStepTabArtifactCreate — workflow.step.tabArtifact.create. A step-panel tab's `Open as
// artifact`: the daemon stores what that tab holds — an inline input, output or log, the step's
// cost or its error — as an artifact of the run's session through ArtifactPublish
// (artifact-payloads.md §Plan-011), and answers its id.
interface WorkflowStepTabArtifactCreateRequest extends WorkflowStepKey {
  which: "input" | "output" | "log" | "cost" | "error";
}
interface WorkflowStepTabArtifactCreateResponse {
  artifactId: ArtifactId;
}

// WorkflowRunRetry — workflow.run.retry. Re-runs from a NAMED STEP: that step and its descendants
// run again, with the prior run's data pinned upstream so the retry feeds on exactly what the
// original fed on.
// It mints a new run in `retry` mode rather than mutating the original, which stays readable. It is
// refused with `workflow.run.stillRunning` — `reason: "sourceRunning"` while the source run is
// still going — and with `workflow.invalidTransition` for a step that did not fail.
interface WorkflowRunRetryRequest {
  workflowRunId: WorkflowRunId;
  fromNodeId: WorkflowNodeId;
  clientIdempotencyKey: string; // a UUID: a resend under the same key after a reconnect answers the first retry's run, never a second (return-or-conflict on the call's own record)
}
interface WorkflowRunRetryResponse {
  workflowRunId: WorkflowRunId; // the new run, never the source
  sourceWorkflowRunId: WorkflowRunId;
  status: "new" | "running";
}

// WorkflowRunRerun — workflow.run.rerun. Re-run on a run's page: a NEW run of the named run's own
// pinned version, with the input and the mode that run was started with, in the session that run
// lives in. The daemon reads all three from the source run, so the request names only the run and
// its key; the workflow's later versions and current inputs play no part. It is the person's own
// start and passes no policy check, and it is offered whatever state the source run is in. The
// answer is a start's answer.
interface WorkflowRunRerunRequest {
  workflowRunId: WorkflowRunId; // the run to re-run
  clientIdempotencyKey: string; // a UUID: a resend under the same key after a reconnect answers the first re-run's run, never a second (return-or-conflict on the call's own record)
}
// → WorkflowRunStartResponse, naming the new run

// WorkflowNodeExecute — workflow.node.execute. Executes one node in the builder against pinned or
// prior input. Run-this-node is the single-node case and run-from-here is the same call with the
// ancestors included: the target's ancestors plus the target run, clean step data is REUSED and
// only dirty nodes are re-executed. The dirty set lives in the builder, but the filtered run is
// computed by the DAEMON, which is authoritative — a client's lattice is a hint, never the plan. It
// runs a SAVED version and never unsaved bytes: a dirty draft is saved first and the version saved
// is the version run. Pinned data is honored here and IGNORED by every trigger-started run.
interface WorkflowNodeExecuteRequest {
  clientIdempotencyKey: string; // a UUID: a resend under the same key after a reconnect answers the first node run's run, never a second (return-or-conflict on the call's own record)
  workflowVersionId: string;
  // Omitted from the builder, where the run lives in the one session the workflow owns and works in the
  // repository the trigger's `Repository` names; a chat that asks for a node run names its own session,
  // as workflow.run.start does, and works in that session's recorded folder.
  sessionId?: SessionId;
  // The project the builder's `Repository` panel names for a node run on a `chat` or `subWorkflow`
  // trigger, which carries no `Repository` of its own; absent for `None`, and on every other trigger,
  // whose `Repository` the daemon reads. A version holding a Git, Read a repo diff or Run tests step
  // with none named is refused `workflow.run.repositoryRequired`.
  projectId?: ProjectId;
  nodeId: WorkflowNodeId;
  // `node` runs the one node; `fromHere` runs its ancestors and it.
  scope: "node" | "fromHere";
  // The nodes the builder believes are dirty. The daemon intersects this with what it can reuse and
  // answers with the set it actually ran, so a stale hint costs a re-execution and never a wrong result.
  dirtyNodeIds?: WorkflowNodeId[];
  // The items the trigger starts on, as the node run's panel gave them; absent, the trigger's earlier
  // data is reused. Items that differ from the trigger's earlier input run the trigger again.
  input?: WorkflowItem[];
}
// Refused as a start of the version is (workflow.version.notFound, workflow.run.startDenied,
// workflow.run.repositoryRequired, workflow.run.inputRequired, workflow.run.idempotencyConflict,
// workspace.executionRoot.unresolved for a project session's node run that cannot be bound to that
// session's working folder, and the rest), and with workflow.node.notFound for a target missing
// from the version's main flow, including a node wired only as a tool.
interface WorkflowNodeExecuteResponse {
  workflowRunId: WorkflowRunId;
  // The nodes the daemon actually executed, in execution order — the authoritative answer to what the
  // filtered run did.
  executedNodeIds: WorkflowNodeId[];
  reusedNodeIds: WorkflowNodeId[];
}

// WorkflowResultsPost — workflow.results.post. Posts a run's results into the session that asks for
// them, as the results row. The `/workflow results` verb sends the session it was typed in, and the
// daemon checks that session is the caller's own before it posts; the agent's
// `workflow_results_post` tool takes no session at all, the daemon deriving it from the invoking
// turn. Results are pulled into a session only from inside that session, never pushed into one that
// did not ask, and a run page carries no send-to-chat action at all. A run that has not finished is
// refused with `workflow.invalidTransition`. The post appends `workflow.results.posted` after the
// run's terminal status.
interface WorkflowResultsPostRequest {
  workflowRunId: WorkflowRunId;
  sessionId: SessionId;
}
interface WorkflowResultsPostResponse {
  workflowRunId: WorkflowRunId;
  posted: true;
}

// WorkflowSubscribe — workflow.subscribe. One stream serves the Runs table, Workflows tab,
// inspector and canvas. Each attachment starts with the shared hold and waiting count.
// That first frame refreshes runs and attention even when the initial connection took retries.
// Further hold changes update the switch. Run, step, definition and schedule changes, removals
// and webhook refresh signals follow. State frames can coalesce by key. Removals and schedule
// `fired` and `skipped` events cannot. A Notify step writes to the attention projection
// (attention-payloads.md §Plan-016 — Notifications And Attention Model).
interface WorkflowSubscribeRequest {
  sessionId?: SessionId; // only that session's runs, steps and run removals, plus the shared hold
  definitionId?: WorkflowDefinitionId;
}
type WorkflowSubscribeNotification =
  | { kind: "run"; run: WorkflowRunSummary }
  | { kind: "runsRemoved"; workflowRunIds: [WorkflowRunId, ...WorkflowRunId[]] }
  | { kind: "definition"; definition: WorkflowDefinitionSummary }
  | { kind: "definitionRemoved"; definitionId: WorkflowDefinitionId }
  // Only without a session filter. A changed binding refreshes all inspectors. Otherwise only
  // the named workflow needs to reread its saved version, token dates and latest call.
  | { kind: "webhookChanged"; definitionId?: WorkflowDefinitionId }
  | { kind: "step"; workflowRunId: WorkflowRunId; step: WorkflowStep }
  // A schedule armed, disarmed, or fired — and a fire the overlap policy SKIPPED, which shows on the
  // workflow's row and on that trigger's panel and is deliberately never a run.
  | {
      kind: "schedule";
      definitionId: WorkflowDefinitionId;
      nodeId: WorkflowNodeId;
      event: "armed" | "disarmed" | "fired" | "skipped";
      scheduledAt: string;
      nextFireAt?: string;
    }
  | { kind: "newRunHold"; held: boolean; waitingStartCount: number };

// WorkflowKindList — workflow.kind.list. The node catalog with its param specs, so the palette, the
// inspector and an agent all read ONE list. One declarative description drives the parameter form, the
// canvas ports, the palette entry and the validation; everything that renders a node is a generic renderer
// over it.
// The request is `EmptyPayload`: it takes no members.
interface WorkflowHandleSpec<Mode extends "inputs" | "outputs"> {
  // `<mode>/<type>/<index>`, such as `outputs/main/1`: the mode is the side the spec stands on, and the
  // type is the spec's own `type`, so a handle is addressable from a stored edge without a lookup. The
  // index is a whole number from 0, with no leading zeros.
  id: `${Mode}/${"main" | "tool"}/${number}`;
  label: string;
  // `main` carries items; `tool` carries a capability.
  type: "main" | "tool";
  maxConnections?: number;
  required?: boolean;
}
// A param's declaration. The `collection` arm is the one that nests, holding a field list and optionally
// repeating; every other param is a leaf of one declared type. `showWhen` is the whole conditional-form
// engine: a param is drawn when the named sibling params hold one of the listed values.
type WorkflowParamSpec =
  | {
      id: string;
      label: string;
      type:
        | "string"
        | "text"
        | "number"
        | "boolean"
        | "select"
        | "multiselect"
        | "json"
        | "expression"
        | "path"
        | "glob"
        | "cron"
        | "secret"
        | "agent"
        | "mcpTool"
        | "callbackTool" // one of the daemon's own callback tools, chosen from agent.callbackTool.list
        | "session"
        | "project"; // a trigger's Repository: one of the person's projects, or None (absent)
      required?: boolean;
      // The only params a `secret://<scope>/<name>` reference resolves in: a step's Credential field, and an
      // HTTP request step's auth and headers. A node never stores a secret: the daemon resolves the
      // reference at step launch, the step record stores the reference and never the value, and a
      // reference in any other param, an expression included, is refused at save.
      sensitive?: boolean;
      default?: unknown;
      help?: string;
      options?: Array<{ value: unknown; label: string }>;
      showWhen?: Record<string, unknown[]>;
    }
  | {
      id: string;
      label: string;
      type: "collection";
      fields: WorkflowParamSpec[];
      multiple?: boolean;
    };
// The catalog lists the initial ports. Where a side derives from parameters, the shared graph
// code computes its handles for each node from the configured input count or rule count.
interface WorkflowNodeKindSpec {
  kind: WorkflowNodeKindId;
  version: number;
  category: "trigger" | "agent" | "human" | "files" | "browser" | "developer" | "flow" | "output";
  displayName: string;
  description: string;
  icon: string;
  aliases?: string[]; // palette search only
  inputs: WorkflowHandleSpec<"inputs">[];
  outputs: WorkflowHandleSpec<"outputs">[];
  inputsDeriveFromParams: boolean;
  outputsDeriveFromParams: boolean;
  params: WorkflowParamSpec[];
  // Omit for one call on the entire input. An empty object runs once per item.
  // A condition uses showWhen rules, including defaults for omitted parameters.
  perItem?: Record<string, unknown[]>;
  capabilities?: {
    cancelable: boolean;
    resumable: boolean;
    sideEffects: "none" | "local" | "external";
    repository: boolean; // true where a run of the kind needs a project's repository
    // When a run of the kind runs in its provider's sandbox: absent never, {} always, else as showWhen
    sandbox?: Record<string, unknown[]>;
  };
}
interface WorkflowKindListResponse {
  kinds: WorkflowNodeKindSpec[];
}

// WorkflowNewRunHoldUpdate — workflow.newRunHold.update. The scheduler-wide hold on STARTING new
// runs. It takes no run id, because it is neither of the two per-run operations: one state per
// daemon over its whole scheduler. With the hold on, a run already going finishes and every new
// start waits — a schedule fire, a webhook, a file event, a chat verb, an agent's tool and a manual
// start alike — and turning it off starts what waited. The count is what the control reads, and the
// reply is the same pair the subscription's `newRunHold` notification carries.
interface WorkflowNewRunHoldUpdateRequest {
  held: boolean;
}
interface WorkflowNewRunHoldState {
  held: boolean;
  waitingStartCount: number;
}

// WorkflowLayoutUpdate — workflow.layout.update. Saves the canvas layout — node positions, the
// viewport and the sticky notes — beside the definition body without minting a version: layout sits
// outside the hashed body, so dragging a node or Tidy up changes no byte, no hash and no version,
// and saved versions are untouched.
interface WorkflowLayoutUpdateRequest {
  definitionId: WorkflowDefinitionId;
  layout: WorkflowLayout;
}
// WorkflowTagsUpdate — workflow.tags.update. Saves the workflow's tags from the builder header's
// chips and its `Add tag` field, at once and without minting a version: tags sit outside the hashed
// body. The whole set each time, so a remove and an add are one write. A tag that breaks the tag
// rule, or repeats another ignoring case, fails the request's parse with nothing written. It
// answers `WorkflowDefinitionSettingResponse`.
interface WorkflowTagsUpdateRequest {
  definitionId: WorkflowDefinitionId;
  tags: string[];
}
// When a setting kept beside the definition was stored.
interface WorkflowDefinitionSettingResponse {
  definitionId: WorkflowDefinitionId;
  updatedAt: string;
}

// WorkflowPermissionLevelUpdate — workflow.permissionLevel.update. Sets the workflow's own
// permission level from the builder's level pill; a new workflow starts at `yolo`. Every run of the
// workflow uses that level wherever the run lives, a chat's session or the workflow's own, and a
// live run takes a change from its next step. The level sits outside the hashed body, so a change
// mints no version.
interface WorkflowPermissionLevelUpdateRequest {
  definitionId: WorkflowDefinitionId;
  level: PermissionLevel;
}
interface WorkflowPermissionLevelUpdateResponse {
  definitionId: WorkflowDefinitionId;
  level: PermissionLevel;
}

// WorkflowBackgroundBrowserUpdate — workflow.backgroundBrowser.update. Sets the workflow's
// background-browser pick from the builder's browser pill; a new workflow reads `settingsDefault`.
// Every later run of the workflow uses it, a live run keeping the browser it started with. The pick
// sits outside the hashed body, so a change mints no version.
interface WorkflowBackgroundBrowserUpdateRequest {
  definitionId: WorkflowDefinitionId;
  pick: "settingsDefault" | "sandboxed" | "notSandboxed";
}
interface WorkflowBackgroundBrowserUpdateResponse {
  definitionId: WorkflowDefinitionId;
  pick: "settingsDefault" | "sandboxed" | "notSandboxed";
}

// WorkflowProviderUpdate — workflow.provider.update. Sets the provider whose sandbox and shell every
// run of the workflow uses for its command steps, read when a run starts. A new workflow is
// prefilled with the provider whose account is marked Default, and is blank where none is; a pick
// can be changed but not cleared. The pick sits outside the hashed body, so a change mints no
// version. A choice without an installed driver is refused with `provider.notFound`.
interface WorkflowProviderUpdateRequest {
  definitionId: WorkflowDefinitionId;
  provider: ProviderId;
}
interface WorkflowProviderUpdateResponse {
  definitionId: WorkflowDefinitionId;
  provider: ProviderId;
}

// WorkflowPinDataUpdate — workflow.pinData.update. Pins test data onto one node, or unpins it with
// `items: null`, from the inspector's Output panel, a run's step panel, or Copy this run into the
// builder — without a new version, because pinned data sits outside the hashed body. Pinned data is
// honored only in manual runs and ignored by every trigger-started run, and a node can be pinned
// only where it has a single `main` output and its items carry no binary payload. A pin stored under
// an empty key, or a key naming a node the version lacks, names no node: a manual run's start
// ignores it and never refuses on it.
interface WorkflowPinDataUpdateRequest {
  definitionId: WorkflowDefinitionId;
  nodeId: WorkflowNodeId;
  items: WorkflowPinnedItem[] | null;
}
interface WorkflowPinDataUpdateResponse {
  definitionId: WorkflowDefinitionId;
  nodeId: WorkflowNodeId;
  pinned: boolean;
}

// WorkflowDraftUpdate — workflow.draft.update. Holds the builder's unsaved draft in the daemon, so
// a reload loses nothing and nothing is kept in window storage. The daemon holds one draft per
// saved workflow, keyed by its definition id, and one for a new workflow, which names no
// definition; the Builder's address names the workflow and carries no draft, so a reload of
// `#/workflows/builder/<definitionId>` or `#/workflows/builder` reads its own draft back. A draft
// of a saved workflow names the version it was opened from. After Restore it also keeps the
// version that supplies package locks for unchanged Code steps. Each update replaces the whole
// draft, which may still lack a trigger. Saving the draft clears it.
type WorkflowDraftUpdateRequest =
  | {
      definitionId: WorkflowDefinitionId;
      basedOnVersionNumber?: number;
      restoredVersionNumber?: number;
      document: WorkflowDraftDocument;
    }
  // The new workflow's draft names no definition, and so no version.
  | { document: WorkflowDraftDocument };
interface WorkflowDraftUpdateResponse {
  updatedAt: string;
}

// WorkflowDraftRead — workflow.draft.read. The draft read back after a reload, by the workflow the
// Builder's address names. A draft that is no longer held is an answer (`draft: null`), not a
// refusal.
interface WorkflowDraftReadRequest {
  definitionId?: WorkflowDefinitionId; // omit for the new workflow's draft
}
interface WorkflowDraftReadResponse {
  // What the last update sent, and when it was stored.
  draft: (WorkflowDraftUpdateRequest & { updatedAt: string }) | null;
}

// WorkflowExpressionPreview — workflow.expression.preview. An expression's value against the
// current item of the last run that executed the node, shown live under the field. Expressions are
// evaluated in the daemon only, on the same engine a run uses, on one of the service's evaluator
// threads that previews keep apart from runs, with no time limit; it stops when the preview is
// replaced or canceled, except that one long built-in call finishes first. The preview never
// resolves a secret: a sensitive field previews the secret's name, never its value.
interface WorkflowExpressionPreviewRequest {
  // The workflow the expression sits in, omitted for a new workflow. The daemon evaluates it in that
  // workflow's held draft, or in its latest saved version where no draft is held.
  definitionId?: WorkflowDefinitionId;
  nodeId: WorkflowNodeId;
  expression: string;
  itemIndex?: number; // the item the inspector's data panels show
}
type WorkflowExpressionPreviewResponse =
  | { ok: true; value: unknown }
  // Why it cannot resolve, in words the field shows in place of a value.
  | { ok: false; reason: string };

// WorkflowVersionDiffRead — workflow.version.diff.read. The structural difference between two
// versions, computed in the daemon over the hashed body only, so node positions never count as a
// change. The canvas highlight and the inspector's old and new params, and the trigger's old and
// new inputs, read it, and so does an agent reading what changed. A changed node carries the whole
// node before and after; the trigger counts as a node and travels with its inputs, so a version
// that changed only the trigger's inputs names the trigger changed and carries both input lists.
interface WorkflowVersionDiffReadRequest {
  fromWorkflowVersionId: string;
  toWorkflowVersionId: string;
}
type WorkflowVersionNode = WorkflowNode | WorkflowTriggerNode;
interface WorkflowVersionDiffReadResponse {
  nodesAdded: WorkflowVersionNode[];
  nodesRemoved: WorkflowVersionNode[];
  nodesChanged: Array<{ before: WorkflowVersionNode; after: WorkflowVersionNode }>;
  edgesAdded: WorkflowEdge[];
  edgesRemoved: WorkflowEdge[];
}

// WorkflowRunDelete — workflow.run.delete. Deletes one run's record, its steps and their data, and
// its capture folder, which holds the run's snapshot points; it is not undoable. A run
// that is `new`, `running` or `waiting`, a run parked on a failed or stopped step, and a chain's
// first run while a later run of its chain is one of those, is refused with
// `workflow.run.notDeletable`, which reads "Cancel it first.", and nothing is deleted. The write
// that deletes the run's rows appends `workflow.run.deleted`, so a rebuild of the runs from the
// session log leaves the run out. The removal rides workflow.subscribe.
interface WorkflowRunDeleteRequest {
  workflowRunId: WorkflowRunId;
}
interface WorkflowRunDeleteResponse {
  workflowRunId: WorkflowRunId;
  deleted: true;
}

// WorkflowRunPurgePreview — workflow.run.purge.preview. What "Delete runs older than…" would
// remove, counted before it runs, so its confirm names it: how many runs go, and how many older
// runs stay because they are marked Keep or are `waiting`. Its request is the one
// workflow.run.purge takes: runs that started before the instant.
interface WorkflowRunPurgeRequest {
  olderThan: string; // RFC 3339 UTC
}
interface WorkflowRunPurgePreviewResponse {
  deleteCount: number;
  keptCount: number;
  waitingCount: number;
}

// WorkflowRunPurge — workflow.run.purge. Deletes the runs older than the instant, each as
// workflow.run.delete deletes one, with its own `workflow.run.deleted`; runs marked Keep and runs
// in `waiting` are untouched. The reply's count is the truth, since runs can change between the
// preview and the delete. It takes `WorkflowRunPurgeRequest` above.
interface WorkflowRunPurgeResponse {
  deletedCount: number;
}

// WorkflowRunKeepSet — workflow.run.keep.update. Marks a run Keep, which `workflow.run.purge`
// leaves untouched, or clears the mark. The change rides workflow.subscribe. The request and the
// reply are one shape.
interface WorkflowRunKeepSet {
  workflowRunId: WorkflowRunId;
  keep: boolean;
}

// WorkflowFixSessionCreate — workflow.fixSession.create. Opens a new session on a failed step's own
// project and checkout — on a run with no project, a `None` run or a chat's run in the chat's own
// folder, a new chat — seeded with the step's name, the input it ran on, the output it failed with,
// and a link to the step's session for reading. The step's own transcript receives nothing; the run
// keeps a link to the new session for its life, and Resume then reruns the step from its original
// input against the fixed checkout. It changes nothing about the run, so it is not a run control
// like cancel and resume. A step that did not fail is refused with `workflow.invalidTransition`.
// Its request is the failed step's `WorkflowStepKey`.
interface WorkflowFixSessionCreateResponse {
  sessionId: SessionId;
}

// WorkflowHumanFormRead — workflow.humanForm.read. A waiting form as the step panel draws it: the
// node's prompt, one field per entry of its input schema in the same param declarations the
// inspector renders, the draft saved so far with its revision, and the submit revision
// workflow.humanForm.submit expects (0 while the step has no accepted answer). Its request is the
// step's `WorkflowStepKey`. A form read on a step no longer waiting is refused with
// `workflow.step.notWaiting`.
interface WorkflowHumanFormReadResponse {
  prompt: string;
  fields: WorkflowParamSpec[];
  formRevision: number;
  draft?: { formState: Record<string, unknown>; revision: number; savedAt: string };
}

// WorkflowRunAttentionList — workflow.run.attention.list. The runs that need someone, which stand
// above the runs table and outside its filters. The runs waiting on a person — an approval, a form,
// a chat reply, a chain's question — come oldest first, the order Next waiting walks them in. Above
// them sit the runs parked on a spent provider account, folded into one entry per account with the
// count of runs it holds, because the entry is keyed by the account and never the run; nobody can
// answer those, so Next waiting never opens one. What it lists moves with workflow.subscribe's run
// notifications.
// The request is `EmptyPayload`: it takes no members.
interface WorkflowRunAttentionListResponse {
  // Every account line first, then the run lines; no account line follows a run line.
  entries: WorkflowRunAttentionEntry[];
  // Next waiting walks only the runs that need an answer.
  waitingOnPersonCount: number;
}
type WorkflowRunAttentionEntry =
  | {
      kind: "run";
      workflowRunId: WorkflowRunId;
      workflowName: string;
      waitCause: Exclude<WorkflowWaitCause, "account" | "timer">;
      waitingStepName: string; // the step that waits, which the entry names
      waitingSince: string;
    }
  | {
      kind: "account";
      account: WorkflowSpentAccount; // the spent account the entry groups by, named as the steps waiting on it name it
      affectedRunCount: number; // at least 1
      waitingSince: string; // the oldest of its runs
      resumeAt?: string; // where the wait armed one
    };

// WorkflowWebhookTokenRotate — workflow.webhookToken.rotate. Only this reply carries the token.
// The listener compares hashes in constant time. A wrong or absent token, a workflow with no
// token and an unknown hook all receive workflow.webhookToken.mismatch (401, Bearer challenge).
// Rotation retires the old token immediately. Already accepted calls retain their place and
// recheck the saved version and current permission to start when released.
// Before admission the listener rejects malformed JSON or more than 64 nested containers
// with HTTP 400 and records invalidBody. A queued input must remain readable after restart.
interface WorkflowWebhookTokenRotateRequest {
  definitionId: WorkflowDefinitionId;
  workflowVersionId: WorkflowVersionId;
  // Omit only to create the first token. Both operations require the current saved version.
  // A version or generation mismatch returns workflow.webhookToken.stale (409) without a write.
  expectedGenerationId?: WorkflowWebhookGenerationId;
}
interface WorkflowWebhookTokenRotateResponse {
  definitionId: WorkflowDefinitionId;
  token: string; // shown once
  generationId: WorkflowWebhookGenerationId; // opaque UUID, independent of the creation time
  createdAt: string;
}

// WorkflowWebhookListenerRead — workflow.webhookListener.read. All addresses use the loopback
// port set in Settings. Triggers show portTaken for an occupied port or unavailable for other
// bind failures in place of the address. The listener never switches ports on its own.
// Settings omits definitionId. The inspector names a saved webhook, including a disabled one.
interface WorkflowWebhookListenerReadRequest {
  definitionId?: WorkflowDefinitionId;
}
interface WorkflowWebhookListenerReadResponse {
  port: number; // 1 to 65535
  state: "listening" | "portTaken" | "unavailable";
  // Present for a saved webhook. A missing workflow or a different trigger kind returns
  // workflow.definition.notFound. A replacement webhook has its own version and starts
  // without its predecessor's token or activity.
  activity?: {
    definitionId: WorkflowDefinitionId;
    workflowVersionId: WorkflowVersionId;
    dates?: { generationId: WorkflowWebhookGenerationId; createdAt: string; lastUsedAt?: string }; // Last use requires authentication with this token.
    lastFire?: WorkflowDefinitionReadResponse["webhookLastFire"];
  };
}

// ---- Workflow secrets. A secret's value is sealed in the keychain, or secrets.json (ADR-036), and
// is written to no document, step record, reply, event, log or error: `secretValue` is write-only
// and no read carries it. A secret's scope is `project` or `shared`, never a session. Its name is
// lowercase letters, digits and hyphens, starting with a letter or digit, at most 64 characters,
// and a sensitive param references it as `secret://<scope>/<name>`. A name that breaks that pattern
// is refused with `workflow.secret.nameInvalid`, and one its scope already holds with
// `workflow.secret.nameTaken`.
// A keychain that is locked or unavailable refuses a write with `workflow.secret.storeUnavailable`
// (`cause: "locked" | "unavailable"`). At step launch a secret the keychain does not hold fails the
// step with `workflow.secret.notFound`, carrying only the reference, and a locked or unavailable
// keychain fails it with `workflow.secret.storeUnavailable`; either offers Retry from this step,
// and neither ever falls back to a plaintext value. ----
type WorkflowSecretScope = "project" | "shared";
type WorkflowSecretId = string & { readonly __brand: "WorkflowSecretId" }; // a UUID the daemon mints
// A secret's place: `project` with `scopeRef`, the project record's id, or `shared` with none. A
// `project/` reference resolves in the project the run works in, so a run in no project resolves
// only shared ones.
type WorkflowSecretPlace = { scope: "project"; scopeRef: ProjectId } | { scope: "shared" };
// One secret as the chooser lists it: its place and name, and never its value.
type WorkflowSecretSummary = { secretId: WorkflowSecretId; name: string } & WorkflowSecretPlace;

// WorkflowSecretList — workflow.secret.list. The secrets a step's Credential chooser offers: every
// secret, the shared ones and each project's, by name. Metadata only. A workflow belongs to no
// project, so the request is the empty payload.
interface WorkflowSecretListResponse {
  secrets: WorkflowSecretSummary[];
}

// WorkflowSecretCreate — workflow.secret.create. A hidden removal intent covers the new item
// until the daemon seals and verifies its value. It then publishes the record and returns the
// new secret's `WorkflowSecretSummary`.
type WorkflowSecretCreateRequest = { name: string; secretValue: string } & WorkflowSecretPlace;

// WorkflowSecretUpdate — workflow.secret.update. Seals and verifies a replacement under a fresh
// opaque key, then selects it and retires the old key atomically. The secretId stays the same.
interface WorkflowSecretUpdateRequest {
  secretId: WorkflowSecretId;
  secretValue: string;
}
// The secret a replace or a delete acted on.
interface WorkflowSecretActResponse {
  secretId: WorkflowSecretId;
}

// WorkflowSecretDelete — workflow.secret.delete. Removes the record and its keychain entry,
// recording the removal first so a crash between the two still finishes it. A version that still
// references the name fails its step with `workflow.secret.notFound`.
interface WorkflowSecretDeleteRequest {
  secretId: WorkflowSecretId;
}

// WorkflowKeptValueList — workflow.keptValue.list. The inspector shows each value beside the run
// that kept it. Both methods use the workflow id alone.
interface WorkflowKeptValueRequest {
  definitionId: WorkflowDefinitionId;
}
interface WorkflowKeptValue {
  name: string;
  value: unknown;
  keptByRunId: WorkflowRunId;
  keptAt: WireInstant;
}
interface WorkflowKeptValueListResponse {
  values: WorkflowKeptValue[];
}

// WorkflowKeptValueClear — workflow.keptValue.clear. Clears the values `Keep for later runs` kept
// for one workflow. Kept values belong to the workflow, not to a version: saving, restoring or
// duplicating a version leaves them, a duplicate starts with none, and deleting the workflow
// deletes them.
interface WorkflowKeptValueClearResponse {
  definitionId: WorkflowDefinitionId;
  clearedCount: number;
}
```
