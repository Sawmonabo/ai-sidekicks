// The pane keeps a provider helper's place across turns, including the runs it dispatched.

import type { AgentTreeMember } from "@ai-sidekicks/contracts/agent/tree";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";

/** One child as the tree draws it: the link, its stable key and how deep it sits. */
export interface ChildRunTreeRow {
  readonly key: string;
  readonly link: ChildRunLink;
  /** 0 for a root, one more for each ancestor in the tree. */
  readonly depth: number;
}

/** The children in tree order, each after its parent and its parent's earlier children. */
export function childRunTreeRows(children: readonly ChildRunLink[]): readonly ChildRunTreeRow[] {
  const keys = new Set(children.map(keyOf));
  const childrenByParentKey = new Map<string, ChildRunLink[]>();
  const roots: ChildRunLink[] = [];
  for (const child of children) {
    const parentKey = parentKeyOf(child);
    if (!keys.has(parentKey)) {
      roots.push(child);
      continue;
    }
    const siblings = childrenByParentKey.get(parentKey) ?? [];
    siblings.push(child);
    childrenByParentKey.set(parentKey, siblings);
  }
  const rows: ChildRunTreeRow[] = [];
  function draw(root: ChildRunLink): void {
    const pending = [{ link: root, depth: 0 }];
    while (pending.length > 0) {
      const { link, depth } = pending.pop()!;
      const key = keyOf(link);
      if (!keys.delete(key)) continue;
      rows.push({ key, link, depth });
      const siblings = childrenByParentKey.get(key);
      if (siblings === undefined) continue;
      for (let index = siblings.length - 1; index >= 0; index -= 1) {
        pending.push({ link: siblings[index]!, depth: depth + 1 });
      }
    }
  }
  for (const root of roots) draw(root);
  // A helper can resume under one of its own past children. Draw that branch once.
  if (keys.size > 0) {
    for (const child of children) {
      if (keys.has(keyOf(child))) draw(child);
    }
  }
  return rows;
}

/** The key of the run or helper that dispatched this child. */
export function parentKeyOf(link: ChildRunLink): string {
  if (link.kind === "run") {
    // The run id alone cannot identify a helper after it has taken another turn.
    const parent = link.head.ancestry.at(-1);
    return parent?.kind === "providerChild"
      ? helperKey(parent.childHandle)
      : runKey(link.parentRunId);
  }
  return link.parentChildHandle === undefined
    ? runKey(link.runId)
    : helperKey(link.parentChildHandle);
}

/** A tree member's key: an agent by its id, a provider's helper by its run and handle. */
export function memberKeyOf(member: AgentTreeMember): string {
  return member.kind === "providerChild"
    ? `helper:${member.runId}:${member.childHandle}`
    : `agent:${member.agentId}`;
}

/** The member key of the child a link draws, matching `memberKeyOf`. */
export function linkMemberKeyOf(link: ChildRunLink): string {
  return link.kind === "run" ? `agent:${link.agentId}` : `helper:${link.runId}:${link.childHandle}`;
}

// The service mints a stable handle for each native helper, even when its carrying run changes.
function keyOf(link: ChildRunLink): string {
  return link.kind === "run" ? runKey(link.childRunId) : helperKey(link.childHandle);
}

function runKey(runId: string): string {
  return `run:${runId}`;
}

function helperKey(childHandle: string): string {
  return `helper:${childHandle}`;
}
