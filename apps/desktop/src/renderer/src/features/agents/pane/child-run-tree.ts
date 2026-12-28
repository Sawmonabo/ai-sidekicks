// Conversation rows keep their place across turns. A transcript still addresses the exact run.

import type { AgentTreeMember } from "@ai-sidekicks/contracts/agent/tree";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { RUN_INITIAL_STATE } from "@ai-sidekicks/contracts/run/state";
import { isRunSettled } from "#renderer/lib/run-state.js";

/** One child as the tree draws it: the link, its stable key and how deep it sits. */
export interface ChildRunTreeRow {
  readonly key: string;
  readonly parentKey: string;
  readonly link: ChildRunLink;
  /** 0 for a root, one more for each ancestor in the tree. */
  readonly depth: number;
}

/** Keep every run for navigation, or one row per conversation for the pane and a dispatch. */
export function childRunTreeRows(
  children: readonly ChildRunLink[],
  by: "agent" | "run",
  failures?: ReadonlyMap<string, string>,
): readonly ChildRunTreeRow[] {
  const aliases = new Map<string, string>();
  const entries = new Map<string, ChildRunLink>();
  for (const child of children) {
    const run = keyOf(child);
    const key = by === "run" ? run : child.childHandle;
    aliases.set(run, key);
    includeRun(entries, key, child, failures);
  }
  const keys = new Set(entries.keys());
  const childrenByParentKey = new Map<string, ChildRunLink[]>();
  const roots: ChildRunLink[] = [];
  const parentOf = (child: ChildRunLink): string => {
    const parent = parentKeyOf(child);
    return aliases.get(parent) ?? parent;
  };
  for (const child of entries.values()) {
    const parentKey = parentOf(child);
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
      const key = aliases.get(keyOf(link))!;
      if (!keys.delete(key)) continue;
      rows.push({ key, link, depth, parentKey: parentOf(link) });
      const siblings = childrenByParentKey.get(key);
      if (siblings === undefined) continue;
      for (let index = siblings.length - 1; index >= 0; index -= 1) {
        pending.push({ link: siblings[index]!, depth: depth + 1 });
      }
    }
  }
  for (const root of roots) draw(root);
  // A helper can resume under one of its own past children. Draw that branch once.
  for (const key of keys) draw(entries.get(key)!);
  return rows;
}

/** Group turns only after matching the dispatcher. A later turn can have a different parent. */
export function siblingRuns(
  rows: readonly ChildRunTreeRow[],
  parentKey: string,
  failures: ReadonlyMap<string, string>,
): readonly ChildRunLink[] {
  const siblings = new Map<string, ChildRunLink>();
  for (const row of rows) {
    if (row.parentKey === parentKey) {
      includeRun(siblings, row.link.childHandle, row.link, failures);
    }
  }
  return [...siblings.values()];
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

// Keep a working run ahead of its queued successors and a canceled later task.
// Once the conversation rests, show its last result in the original position.
function includeRun(
  entries: Map<string, ChildRunLink>,
  key: string,
  child: ChildRunLink,
  failures: ReadonlyMap<string, string> | undefined,
): void {
  const previous = entries.get(key);
  if (
    previous === undefined ||
    isRunSettled(previous.state) ||
    (!isRunSettled(child.state) &&
      (failures?.has(child.childRunId) ||
        (previous.state === RUN_INITIAL_STATE &&
          child.state !== RUN_INITIAL_STATE &&
          !failures?.has(previous.childRunId))))
  ) {
    entries.set(key, child);
  }
}

function parentKeyOf(link: ChildRunLink): string {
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
