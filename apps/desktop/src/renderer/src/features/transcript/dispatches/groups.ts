import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { classifyTranscriptRow } from "../rows/kind.js";
import type { TranscriptWindowModel } from "../window/transcript-window.js";

/** Keep the same dispatch rows while the conversation grows past their anchors. */
export class DispatchGroups {
  #runs: TranscriptWindowModel["childRunEntryByRowId"] | undefined;
  #handoffs: TranscriptWindowModel["handoffEntryByRowId"] | undefined;
  #links: readonly ChildRunLink[] | undefined;
  #parent: ChildRunLink | undefined;
  #groups: Groups = NO_DISPATCHES;

  /** A new anchor or changed tree can join siblings or move a helper under a different parent. */
  public read(
    model: TranscriptWindowModel,
    links: readonly ChildRunLink[],
    parent: ChildRunLink | undefined,
  ): Groups {
    if (
      this.#runs !== model.childRunEntryByRowId ||
      this.#handoffs !== model.handoffEntryByRowId ||
      this.#links !== links ||
      this.#parent !== parent
    ) {
      this.#runs = model.childRunEntryByRowId;
      this.#handoffs = model.handoffEntryByRowId;
      this.#links = links;
      this.#parent = parent;
      this.#groups = groupDispatches(model, links, parent);
    }
    return this.#groups;
  }
}

type Groups = ReadonlyMap<string, readonly string[]>;

// A group's first row anchors its adjacent siblings. Each draws its own descendants.
function groupDispatches(
  model: TranscriptWindowModel,
  links: readonly ChildRunLink[],
  parent: ChildRunLink | undefined,
): Groups {
  if (
    links.length === 0 ||
    (model.childRunEntryByRowId.size === 0 && model.handoffEntryByRowId.size === 0)
  )
    return NO_DISPATCHES;
  const roots = new Map<string, ChildRunLink>();
  const children = new Set<string>();
  for (const link of links) {
    children.add(link.childRunId);
    if (isDirectChild(link, parent)) roots.set(link.childRunId, link);
  }
  if (roots.size === 0) return NO_DISPATCHES;
  const groups = new Map<string, string[]>();
  let siblings: { parentId: string; ids: string[]; superseded: boolean } | undefined;
  for (const row of model.rows) {
    // A helper can have both a handoff and its own creation. Keep whichever arrived first.
    const id =
      model.childRunEntryByRowId.get(row.id)?.summary.runId ??
      model.handoffEntryByRowId.get(row.id)?.childRunId;
    if (id !== undefined) {
      const root = roots.get(id);
      if (root === undefined) continue;
      roots.delete(id);
      const parentId = root.kind === "run" ? root.parentRunId : root.runId;
      const superseded = model.supersededRowIds.has(row.id);
      if (
        siblings === undefined ||
        siblings.parentId !== parentId ||
        siblings.superseded !== superseded
      ) {
        siblings = { parentId, ids: [], superseded };
        groups.set(row.id, siblings.ids);
      }
      siblings.ids.push(id);
      if (roots.size === 0) break;
    } else if (
      siblings !== undefined &&
      (row.kind === "general" || row.runId === parent?.childRunId || !children.has(row.runId)) &&
      (model.systemMessageByRowId.has(row.id) || classifyTranscriptRow(row) !== undefined)
    ) {
      siblings = undefined;
    }
  }
  return groups;
}

const NO_DISPATCHES: Groups = new Map();

function isDirectChild(link: ChildRunLink, parent: ChildRunLink | undefined): boolean {
  if (parent === undefined) return link.head.ancestry.length === 1;
  if (link.kind === "run") {
    const ancestor = link.head.ancestry.at(-1);
    return ancestor?.kind === "providerChild"
      ? ancestor.childHandle === parent.childHandle
      : link.parentRunId === parent.childRunId;
  }
  return link.parentChildHandle === undefined
    ? link.runId === parent.childRunId
    : link.parentChildHandle === parent.childHandle;
}
