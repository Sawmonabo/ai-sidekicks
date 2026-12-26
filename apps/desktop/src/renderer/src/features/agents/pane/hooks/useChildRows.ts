import { useMemo } from "react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ChildRunTreeRow } from "../child-run-tree.js";
import { useChildMarks } from "#renderer/services/daemon/hooks/useChildMarks.js";
import type { ChildMarkLookup } from "#renderer/store/agents/marks.js";

/** Resolve the saved names and marks on the pane's tree or one conversation dispatch. */
export function useChildRows(
  bridge: PlatformBridge,
  sessionId: string,
  tree: readonly ChildRunTreeRow[],
): {
  readonly rows: readonly ChildRunTreeRow[];
  readonly markOf: ChildMarkLookup;
} {
  const children = useMemo(() => tree.map((row) => row.link), [tree]);
  const markOf = useChildMarks(bridge, sessionId, children);
  const rows = useMemo(
    () =>
      tree.map((row) => {
        const { link } = row;
        const name = markOf(link)?.name;
        return name === undefined || name === link.head.agentName
          ? row
          : { ...row, link: { ...link, head: { ...link.head, agentName: name } } };
      }),
    [tree, markOf],
  );
  return { rows, markOf };
}
