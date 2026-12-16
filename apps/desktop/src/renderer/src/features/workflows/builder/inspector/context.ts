import type { WorkflowTriggerNode } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { PartialExecution } from "../../start/RunNow.js";
import type { BuilderLocation } from "../author.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";

/** One selected node and the saved workflow and run its inspector reads from. */
export interface Inspection {
  readonly node: WorkflowTriggerNode;
  readonly editing: WorkflowEditing;
  readonly kinds: WorkflowNodeKindSpec[];
  readonly run: WorkflowRunReadResponse | undefined;
  readonly location: BuilderLocation;
  readonly startRun: (execution: PartialExecution) => void;
}

/** A schema field dragged into a parameter carries the full expression. */
export const EXPRESSION_FORMAT = "application/x-workflow-expression";
