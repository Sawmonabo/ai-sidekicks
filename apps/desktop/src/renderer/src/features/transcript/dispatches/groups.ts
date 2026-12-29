import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { childParents, childRunKey } from "#renderer/lib/child-run-parent.js";
import { classifyTranscriptRow } from "../rows/kind.js";
import type { TranscriptWindowModel } from "../window/transcript-window.js";
import { queuedHelperHandle } from "./child-run-entries.js";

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
  const helpers = new Map<string, string>();
  const children = new Set<string>();
  const parents = childParents(links);
  const parentKey = parent === undefined ? undefined : childRunKey(parent);
  for (const link of links) {
    children.add(link.childRunId);
    const owner = parents.get(childRunKey(link))!;
    if (parentKey === undefined ? !owner.isLead : owner.key !== parentKey) continue;
    roots.set(link.childRunId, link);
    if (link.kind === "providerChild") helpers.set(link.childHandle, link.childRunId);
  }
  if (roots.size === 0) return NO_DISPATCHES;
  const groups = new Map<string, string[]>();
  let siblings: { parentId: string; ids: string[]; superseded: boolean } | undefined;
  for (const row of model.rows) {
    // The first launch, handoff or creation keeps its place even when a resume changed the run.
    const handle = queuedHelperHandle(row);
    const id =
      (handle === undefined ? undefined : helpers.get(handle)) ??
      model.childRunEntryByRowId.get(row.id)?.summary.runId ??
      model.handoffEntryByRowId.get(row.id)?.childRunId;
    if (id !== undefined) {
      const root = roots.get(id);
      if (root === undefined) continue;
      roots.delete(id);
      const parentId = parents.get(childRunKey(root))!.key;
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
