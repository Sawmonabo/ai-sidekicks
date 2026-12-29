import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { classifyTranscriptRow } from "../rows/kind.js";
import { PublishedKeyedList } from "../window/published-keyed-list.js";
import { queuedHelperHandle } from "./child-run-entries.js";
import type { DispatchScope } from "./launches.js";

/** Admit the first verified anchor for each direct child before the activity fold sees it. */
export class DispatchGroups {
  readonly #scope: DispatchScope;
  readonly #helpers = new Map<string, string>();
  readonly #placed = new Set<string>();
  readonly #groups = new PublishedKeyedList<Dispatch, readonly string[]>(
    (group) => group.rowId,
    (group) => group.ids,
  );
  #siblings: { position: number; parentId: string; superseded: boolean } | undefined;

  public constructor(scope: DispatchScope) {
    this.#scope = scope;
    for (const [id, root] of scope.roots) {
      if (root.handle !== undefined) this.#helpers.set(root.handle, id);
    }
  }

  /** A launch stays on its own call. Otherwise adjacent siblings share their first row. */
  public admit(
    row: ProjectedTranscriptRow,
    anchoredId: string | undefined,
    isNotification: boolean,
  ): boolean {
    if (this.#placed.size === this.#scope.roots.size) return false;
    const handle = queuedHelperHandle(row);
    const id = (handle === undefined ? undefined : this.#helpers.get(handle)) ?? anchoredId;
    if (id === undefined) {
      if (
        this.#siblings &&
        (row.kind === "general" || !this.#scope.childRuns.has(row.runId)) &&
        (isNotification || classifyTranscriptRow(row) !== undefined)
      )
        this.#siblings = undefined;
      return false;
    }
    const root = this.#scope.roots.get(id);
    if (!root || this.#placed.has(id)) return false;
    this.#placed.add(id);
    const superseded = row.kind !== "general" && row.superseded !== undefined;
    const siblings = this.#siblings;
    if (
      row.dispatchChildRunId === undefined &&
      siblings?.parentId === root.parentId &&
      siblings.superseded === superseded
    ) {
      const group = this.#groups.at(siblings.position)!;
      this.#groups.set(siblings.position, { ...group, ids: [...group.ids, id] });
      return false;
    }
    const position = this.#groups.push({ rowId: row.id, ids: [id] });
    this.#siblings =
      row.dispatchChildRunId === undefined
        ? { position, parentId: root.parentId, superseded }
        : undefined;
    return true;
  }

  /** The anchor rows that draw a dispatch, stable across updates to their children's figures. */
  public rows(): ReadonlyMap<string, readonly string[]> {
    return this.#groups.map();
  }
}

interface Dispatch {
  readonly rowId: string;
  readonly ids: readonly string[];
}
