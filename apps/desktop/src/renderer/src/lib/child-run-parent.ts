import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";

/** A separately dispatched run has its own row. A native helper keeps its row across turns. */
export function childRunKey(link: ChildRunLink): string {
  return link.kind === "run" ? `run:${link.childRunId}` : `helper:${link.childHandle}`;
}

/** The parent seen by the pane and the conversation, keyed by the child's own row. */
export function childParents(
  links: readonly ChildRunLink[],
): ReadonlyMap<string, { key: string; isLead: boolean }> {
  const parents = new Map<string, { key: string; isLead: boolean }>();
  const ordered = new Map<string, number>();
  links.forEach((link, index) => {
    const id = childRunKey(link);
    ordered.set(id, index);
    const { ancestry } = link.head;
    parents.set(id, {
      key: childParentKey(link),
      isLead: ancestry.length === 1 && ancestry[0]?.kind === "agent",
    });
  });

  // A helper can resume under one of its own descendants. Each run still has
  // one parent, but folding turns by handle closes a loop. Keep the original
  // dispatch of its oldest member, then follow the remaining links as usual.
  const visited = new Set<string>();
  for (const start of parents.keys()) {
    let id = start;
    if (visited.has(id)) continue;
    const chain = new Set<string>();
    while (parents.has(id) && !visited.has(id)) {
      visited.add(id);
      chain.add(id);
      id = parents.get(id)!.key;
    }
    if (!chain.has(id)) continue;
    let first = ordered.get(id)!;
    for (let next = parents.get(id)!.key; next !== id; next = parents.get(next)!.key) {
      first = Math.min(first, ordered.get(next)!);
    }
    const root = links[first]!;
    const carrier = root.kind === "providerChild" ? root.launch?.runId : undefined;
    const key = carrier === undefined ? `root:${root.childRunId}` : `run:${carrier}`;
    parents.set(childRunKey(root), {
      key,
      isLead: !parents.has(key) && root.head.ancestry[0]?.kind === "agent",
    });
  }
  return parents;
}

// A late correction can name a native parent whose original run has since ended.
function childParentKey(link: ChildRunLink): string {
  if (link.kind === "providerChild" && link.parentChildHandle !== undefined)
    return `helper:${link.parentChildHandle}`;
  const parent = link.head.ancestry.at(-1);
  if (parent?.kind === "providerChild") return `helper:${parent.childHandle}`;
  return `run:${link.kind === "run" ? link.parentRunId : link.runId}`;
}
