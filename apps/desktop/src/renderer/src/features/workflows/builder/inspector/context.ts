import type {
  WorkflowDocument,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { BuilderLocation } from "../author.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";

/** A path chosen from the current input, available until applied or cleared. */
export interface InputFieldChoice {
  readonly path: string | undefined;
  readonly choose: (path: string | undefined) => void;
}

/** One selected node and the saved workflow and run its inspector reads from. */
export interface Inspection {
  readonly node: WorkflowTriggerNode;
  readonly editing: WorkflowEditing;
  readonly summary: WorkflowDefinitionSummary | undefined;
  readonly locale: string;
  readonly kinds: WorkflowNodeKindSpec[];
  readonly run: WorkflowRunReadResponse | undefined;
  readonly runDocument: WorkflowDocument | undefined;
  readonly location: BuilderLocation;
  readonly stale: boolean;
  readonly inputField?: InputFieldChoice | undefined;
  /** The latest execution's input revision, independent of the pass being inspected. */
  readonly previewKey?: string | undefined;
}

/** A schema field dragged into a parameter carries the full expression. */
export const EXPRESSION_FORMAT = "application/x-workflow-expression";

/** A press and a drop insert the same reference, never the sample value. */
export function inputExpression(path: string): string {
  return `={{ ${path} }}`;
}

/** Keep incomplete text editable without sending an unreadable node to the graph or draft store. */
export function inspectorInput(
  editing: WorkflowEditing,
  path: string,
  value: string | number,
  change: (text: string) => void,
  accepts?: (text: string) => boolean,
): {
  value: string | number;
  "aria-invalid": boolean;
  onChange: React.ChangeEventHandler<HTMLInputElement | HTMLTextAreaElement>;
} {
  const incomplete = editing.unfinished.get(path);
  return {
    value: incomplete ?? value,
    "aria-invalid": incomplete !== undefined,
    onChange(event) {
      const text = event.target.value;
      const valid =
        text.trim() !== "" &&
        (typeof value !== "number" ||
          (event.target.validity.valid && Number.isSafeInteger(Number(text)))) &&
        (accepts?.(text) ?? true);
      editing.holdInput(path, valid ? undefined : text);
      if (valid) change(text);
    },
  };
}
