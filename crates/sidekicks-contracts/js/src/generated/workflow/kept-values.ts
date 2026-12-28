// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A workflow's kept values: what `Keep for later runs` holds for the workflow's later runs, and clearing them, with its method table.

import type { WireInstant } from "../internal/wire-scalars.js";
import type { WorkflowDefinitionId } from "./definition/document.js";
import type { WorkflowRunId } from "./run/id.js";

/**
 * One write of one kept value. Replacing a value always assigns a fresh revision.
 */
export type WorkflowKeptValueRevisionId = string & {
  readonly __brand: "WorkflowKeptValueRevisionId";
};

/**
 * The workflow whose kept values to list.
 */
export interface WorkflowKeptValueListRequest {
  /**
   * The workflow.
   */
  definitionId: WorkflowDefinitionId;
}
/**
 * One value a workflow keeps: its name, the value, the run that kept it and when.
 */
export interface WorkflowKeptValue {
  /**
   * Identifies the exact value and provenance presented for review.
   */
  revisionId: WorkflowKeptValueRevisionId;
  /**
   * The name later runs read it by.
   */
  name: string;
  /**
   * The value.
   */
  value: unknown;
  /**
   * The run that kept it.
   */
  keptByRunId: WorkflowRunId;
  /**
   * When it was kept.
   */
  keptAt: WireInstant;
}
/**
 * All values later runs of this workflow can read by name.
 */
export interface WorkflowKeptValueListResponse {
  /**
   * The values ordered by name.
   */
  values: WorkflowKeptValue[];
}
/**
 * Clears only the exact set presented by the list the person confirmed.
 */
export interface WorkflowKeptValueClearRequest {
  /**
   * The workflow.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * Every reviewed revision in the list's name order.
   */
  expectedRevisionIds: WorkflowKeptValueRevisionId[];
}
/**
 * The `workflow.keptValue.clear` result: how many kept values went.
 */
export interface WorkflowKeptValueClearResponse {
  /**
   * The workflow.
   */
  definitionId: WorkflowDefinitionId;
  /**
   * How many kept values were cleared.
   */
  clearedCount: number;
}

/** The methods of {@link WORKFLOW_KEPT_VALUE_METHOD_DESCRIPTORS}, each with its kind. */
export interface WorkflowKeptValueMethodDescriptors {
  readonly "workflow.keptValue.list": {
    readonly method: "workflow.keptValue.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "workflow.keptValue.clear": {
    readonly method: "workflow.keptValue.clear";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link WORKFLOW_KEPT_VALUE_METHOD_DESCRIPTORS}. */
export interface WorkflowKeptValueMethodTypes {
  readonly "workflow.keptValue.list": {
    readonly params: WorkflowKeptValueListRequest;
    readonly result: WorkflowKeptValueListResponse;
  };
  readonly "workflow.keptValue.clear": {
    readonly params: WorkflowKeptValueClearRequest;
    readonly result: WorkflowKeptValueClearResponse;
  };
}
/** Methods for inspecting and clearing kept values. */
export const WORKFLOW_KEPT_VALUE_METHOD_DESCRIPTORS: WorkflowKeptValueMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "workflow.keptValue.list": /* @__PURE__ */ Object.freeze({
      method: "workflow.keptValue.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "workflow.keptValue.clear": /* @__PURE__ */ Object.freeze({
      method: "workflow.keptValue.clear",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
