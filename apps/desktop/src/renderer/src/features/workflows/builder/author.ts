import type { WorkflowDraftDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import type {
  WorkflowDefinitionReadResponse,
  WorkflowDefinitionSummary,
} from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { PartialExecution } from "../start/RunNow.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { WorkflowFiles } from "../definitions/hooks/useWorkflowFiles.js";
import type { WorkflowVersionsHandoff } from "../handoffs.js";
import type { WorkflowReadSources } from "../reading.js";

/** The builder tab and its navigation to saved workflows and runs. */
export interface BuilderLocation {
  readonly definitionId: string | undefined;
  readonly frameStore: WindowStore;
  readonly sources: WorkflowReadSources;
  readonly definitions: readonly WorkflowDefinitionSummary[];
  readonly files: WorkflowFiles;
  readonly missing: () => void;
  readonly refresh: () => void;
  readonly openRun: (id: string) => void;
  readonly copy?: WorkflowRunReadResponse | undefined;
  readonly version?: WorkflowVersionsHandoff | undefined;
  readonly pendingRun?: "manual" | PartialExecution | undefined;
  readonly afterCreate?: (next: "manual" | PartialExecution) => void;
  readonly onConsume?: () => void;
  readonly showRuns: (target: WorkflowVersionsHandoff) => void;
}

/** One initial read. A list refresh cannot replace edits under the pointer. */
export interface EditorStart {
  readonly saved: WorkflowDefinitionReadResponse | undefined;
  readonly document: WorkflowDraftDocument;
  readonly restoredVersion?: number;
  readonly keepDraft?: boolean;
  readonly kinds: WorkflowNodeKindSpec[];
}
