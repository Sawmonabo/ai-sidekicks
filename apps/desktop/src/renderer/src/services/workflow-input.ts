import {
  validateWorkflowDraftDocument,
  type WorkflowDraftDocument,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import {
  validateWorkflowPinnedItem,
  type WorkflowPinnedItem,
} from "@ai-sidekicks/contracts/workflow/definition/item";

/** Parse the clipboard's plain text before any graph code reads it as a workflow. */
export function readWorkflowSelection(text: string): WorkflowDraftDocument {
  const invalid = "Paste a selection copied from a workflow.";
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch (error: unknown) {
    if (!(error instanceof SyntaxError)) throw error;
    throw new Error(invalid, { cause: error });
  }
  if (!validateWorkflowDraftDocument(value)) throw new Error(invalid);
  return value;
}

/** Read edited test data, rejecting invalid JSON and items that carry binary files. */
export function readWorkflowPin(text: string): WorkflowPinnedItem[] {
  const value: unknown = JSON.parse(text);
  if (!Array.isArray(value) || !value.every((item: unknown) => validateWorkflowPinnedItem(item))) {
    throw new Error("Enter an array of items with a json field and no binary files.");
  }
  return value;
}
