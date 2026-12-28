import {
  fileReadOf,
  readDisclosureKey,
  type FileRead,
  type ReadStretch,
} from "../runs/read-stretches.js";
import type { ViewportRow } from "../viewport/snapshot.js";
import { FilteredMap } from "../window/map-views.js";
import type { TranscriptWindowModel } from "../window/transcript-window.js";

/**
 * Fold only visible neighbors in one admitted run window. A header, notification, undo
 * boundary or window cut always ends the stretch. Remove the hidden members from the
 * drawn lookup too, so a message link opens the disclosure before requesting its row.
 */
export function foldAdjacentReads(
  drawn: TranscriptWindowModel,
  opened: ReadonlySet<string>,
): TranscriptWindowModel {
  const repeated = new Set<string>();
  for (const [key, group] of drawn.runGroupByHeaderKey) {
    for (const tool of group.toolCounts.values()) {
      if (tool.word === "Read" && tool.count > 1) {
        repeated.add(key);
        break;
      }
    }
  }
  if (!repeated.size) return drawn;
  const byKey = new Map<string, ReadStretch>();
  const hiddenByRowId = new Map<string, string>();
  const viewportRows: ViewportRow[] = [];
  let start = 0;
  let members: FileRead[] = [];
  let previous: ViewportRow | undefined;
  function flush(): void {
    const first = members[0];
    if (first && members.length > 1) {
      const identity = drawn.viewportRows[start] as ViewportRow;
      const key = readDisclosureKey(first.row.id);
      const openedKeys = members
        .map(({ row }) => readDisclosureKey(row.id))
        .filter((id) => opened.has(id));
      byKey.set(key, { key, members, openedKeys });
      viewportRows.push({ ...identity, key });
      if (!openedKeys.length) {
        for (const { row } of members) hiddenByRowId.set(row.id, key);
        members = [];
        return;
      }
    }
    for (let i = 0; i < members.length; i++)
      viewportRows.push(drawn.viewportRows[start + i] as ViewportRow);
    members = [];
  }
  for (const [index, identity] of drawn.viewportRows.entries()) {
    const read =
      identity.parentKey !== undefined && repeated.has(identity.parentKey)
        ? fileReadOf(drawn.rowsByKey.get(identity.key))
        : undefined;
    if (
      !read ||
      !previous ||
      previous.parentKey !== identity.parentKey ||
      drawn.supersededRowIds.has(previous.key) !== drawn.supersededRowIds.has(identity.key)
    ) {
      flush();
    }
    if (read) {
      if (!members.length) start = index;
      members.push(read);
    } else {
      viewportRows.push(identity);
    }
    previous = identity;
  }
  flush();
  if (!byKey.size) return drawn;
  return {
    ...drawn,
    viewportRows,
    rowsByKey: new FilteredMap(drawn.rowsByKey, (key) => !hiddenByRowId.has(key)),
    rows: drawn.rows.filter((row) => !hiddenByRowId.has(row.id)),
    reads: { byKey, hiddenByRowId },
  };
}
