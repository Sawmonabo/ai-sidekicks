import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import type { WorkflowDraft } from "@ai-sidekicks/contracts/workflow/definition/builder";
import type {
  WorkflowDefinitionReadResponse,
  WorkflowDefinitionUpdateRequest,
} from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { BuilderReading } from "./author.js";

/** Only an unanswered update has a definition and base version to check after reconnect. */
export interface UnansweredUpdate {
  readonly request: WorkflowDefinitionUpdateRequest;
  readonly edit: object;
  readonly before: BuilderReading["state"];
  readonly draft: WorkflowDraft | undefined;
}

/** Compare the submitted graph and pin edits. Layout, tags and other pins change independently. */
export function matchingUpdate(
  unanswered: UnansweredUpdate | undefined,
  state: BuilderReading["state"],
  lastWrite: WorkflowDraft | undefined,
): WorkflowDefinitionReadResponse | undefined {
  if (!unanswered || state === unanswered.before || state.kind !== "loaded") return undefined;
  const { request } = unanswered;
  const { saved, held } = state.value;
  if (
    !saved ||
    saved.deletedAt !== undefined ||
    saved.id !== request.definitionId ||
    saved.versionNumber !== request.expectedVersionNumber + 1
  )
    return undefined;
  // A user Save clears its draft atomically. A later local edit may already have
  // written another one. Never adopt or replace another writer's draft.
  if (
    held &&
    (!deepEqual(held, lastWrite) ||
      (request.builderSave === "draft" && lastWrite === unanswered.draft))
  )
    return undefined;
  const { layout: _layout, tags: _tags, pinData, ...submitted } = request.document;
  const { layout: _positions, tags: _labels, pinData: pins, ...stored } = saved.document;
  if (!deepEqual(submitted, stored)) return undefined;
  for (const [id, items] of Object.entries(pinData ?? {})) {
    if (!deepEqual(items, pins?.[id])) return undefined;
  }
  return saved;
}
