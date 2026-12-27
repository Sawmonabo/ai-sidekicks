import type { BoundDocument } from "./document.js";
import type { WorkflowDraftReadResponse } from "@ai-sidekicks/contracts/workflow/definition/builder";
import type { WorkflowQuery } from "../hooks/useWorkflowQuery.js";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { PartialExecution } from "../hooks/useWorkflowStart.js";
import type { WorkflowsScreenHold } from "../hooks/useWorkflowsScreen.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { WorkflowFiles } from "../definitions/hooks/useWorkflowFiles.js";
import type { WorkflowVersionsHandoff } from "../handoffs.js";
import type { WorkflowReadSources } from "../reading.js";

/** A run requested while saving a new definition, scoped to the version just created. */
export interface PendingRun {
  readonly routeWriteCount: number;
  readonly workflowVersionId: WorkflowDefinitionReadResponse["workflowVersionId"];
  readonly execution: "manual" | PartialExecution;
}

/** The builder tab and its navigation to saved workflows and runs. */
export interface BuilderLocation {
  readonly definitionId: string | undefined;
  readonly hasServiceAnswered: boolean;
  readonly frameStore: WindowStore;
  readonly sources: WorkflowReadSources;
  readonly definitions: WorkflowsScreenHold["definitions"];
  readonly definitionsFailure: WorkflowsScreenHold["namingRefusal"]["definitions"];
  readonly files: WorkflowFiles;
  readonly missing: () => void;
  readonly refresh: () => void;
  readonly openRun: (id: string) => void;
  readonly copy?: WorkflowRunReadResponse | undefined;
  readonly version?: WorkflowVersionsHandoff | undefined;
  readonly pendingRun?: PendingRun | undefined;
  readonly afterCreate?: (next: PendingRun) => void;
  readonly onConsume?: () => void;
  readonly showRuns: (target: WorkflowVersionsHandoff) => void;
}

/** The builder keeps reading the durable pair on reconnect, even after the editor opens. */
export type BuilderReading = WorkflowQuery<{
  readonly saved: WorkflowDefinitionReadResponse | undefined;
  readonly held: WorkflowDraftReadResponse["draft"];
}>;

/** One initial read. A list refresh cannot replace edits under the pointer. */
export interface EditorStart extends BoundDocument {
  readonly held: WorkflowDraftReadResponse["draft"];
  readonly saved: WorkflowDefinitionReadResponse | undefined;
  /** Package locks for unchanged steps come from this version, even after further edits. */
  readonly restoredVersion?: number | undefined;
  readonly keepDraft?: boolean;
  readonly kinds: WorkflowNodeKindSpec[];
}
