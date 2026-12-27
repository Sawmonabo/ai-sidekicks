// Matching a typed definition name against the enumeration, and offering candidates. The match is
// exact and case-insensitive with no prefix arm: a run is not undoable by typing more, so
// `deploy` must never start `deploy-production`. Case is folded with the library's own fold,
// because the library holds a name once under it. Candidates are a prefix reading, since an
// unfinished word is a prefix.

import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";

/** Prefer the longest exact name at a word boundary. Folding can change its length,
 * so take the unmodified argument text from the original line.
 */
export function matchWorkflowDefinition(
  definitions: readonly WorkflowDefinitionSummary[],
  line: string,
): { readonly definition: WorkflowDefinitionSummary; readonly tail: string } | undefined {
  const names = new Map<string, WorkflowDefinitionSummary>();
  let longest = 0;
  for (const definition of definitions) {
    const key = foldName(definition.name);
    longest = Math.max(longest, key.length);
    names.set(key, definition);
  }
  let result: { definition: WorkflowDefinitionSummary; tail: string } | undefined;
  for (const word of line.matchAll(/\S+/gu)) {
    const end = word.index + word[0].length;
    const key = foldName(line.slice(0, end));
    if (key.length > longest) break;
    const definition = names.get(key);
    if (definition !== undefined) result = { definition, tail: line.slice(end).trim() };
  }
  return result;
}

/**
 * The definitions a partially typed name could still become; an empty prefix offers all.
 */
export function workflowDefinitionCandidates(
  definitions: readonly WorkflowDefinitionSummary[],
  typedPrefix: string | undefined,
): readonly WorkflowDefinitionSummary[] {
  const wanted = typedPrefix === undefined ? "" : foldName(typedPrefix);
  return definitions.filter((definition) => foldName(definition.name).startsWith(wanted));
}
