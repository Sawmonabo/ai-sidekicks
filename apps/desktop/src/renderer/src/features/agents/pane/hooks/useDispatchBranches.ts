import { useMemo, useSyncExternalStore } from "react";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { Emitter } from "#renderer/lib/emitter.js";
import type { ChildDispatchProps } from "#renderer/registries/transcript/child.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { childRunTreeRows, type ChildRunTreeRow } from "../child-run-tree.js";

interface DispatchIndex {
  readonly rows: readonly ChildRunTreeRow[];
  readonly byRun: ReadonlyMap<string, number>;
}

class DispatchBranches {
  readonly #changes = new Emitter<void>("dispatch folds");
  #folded: ReadonlySet<string> = new Set();
  // Every mounted group indexes the same reading, including while a new tree is being drawn.
  readonly #indices = new WeakMap<readonly ChildRunLink[], DispatchIndex>();

  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);
  public snapshot = (): ReadonlySet<string> => this.#folded;

  public toggle = (id: string): void => {
    const next = new Set(this.#folded);
    if (!next.delete(id)) next.add(id);
    this.#folded = next;
    this.#changes.emit();
  };

  /** Each root and all its descendants, in tree order and at relative depth. */
  public rowsOf(
    links: readonly ChildRunLink[],
    childRunIds: readonly string[],
  ): readonly ChildRunTreeRow[] {
    let index = this.#indices.get(links);
    if (index === undefined) {
      const rows = childRunTreeRows(links);
      const byRun = new Map<string, number>();
      rows.forEach(({ link }, position) => byRun.set(link.childRunId, position));
      index = { rows, byRun };
      this.#indices.set(links, index);
    }
    const { rows, byRun } = index;
    const positions: number[] = [];
    for (const id of childRunIds) {
      const position = byRun.get(id);
      if (position !== undefined) positions.push(position);
    }
    const group: ChildRunTreeRow[] = [];
    let end = 0;
    for (const start of positions.sort((left, right) => left - right)) {
      if (start < end) continue;
      const depth = rows[start]!.depth;
      end = start;
      do {
        const row = rows[end]!;
        group.push(depth === 0 ? row : { ...row, depth: row.depth - depth });
        end += 1;
      } while (end < rows.length && rows[end]!.depth > depth);
    }
    return group;
  }
}

const BRANCHES = new HeldValueKey<DispatchBranches>();

/** Keep nested folds on the session when a dispatch scrolls out of the drawn window. */
export function useDispatchBranches({ foldStore, links, childRunIds }: ChildDispatchProps): {
  readonly tree: readonly ChildRunTreeRow[];
  readonly folded: ReadonlySet<string>;
  readonly toggle: DispatchBranches["toggle"];
} {
  const branches = foldStore.heldValues.valueOf(BRANCHES, () => new DispatchBranches());
  const folded = useSyncExternalStore(branches.subscribe, branches.snapshot);
  const tree = useMemo(() => branches.rowsOf(links, childRunIds), [branches, links, childRunIds]);
  return { tree, folded, toggle: branches.toggle };
}
