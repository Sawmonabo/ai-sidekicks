import { useEffect, useState } from "react";

import { isIdentifierShaped } from "#renderer/lib/identifier-grammar.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ReadingAnchorState } from "../reading-anchor.js";

const KEY = "transcript-place";
const PLACE = new HeldValueKey<{ current: SavedPoint | null | undefined }>();

/** A passive landing uses history like a link, but leaves focus where the person put it. */
export interface ReadingPlace {
  readonly saved: SavedPoint | undefined;
  readonly keep: (reading: ReadingAnchorState) => void;
}

/** Keep only an event cursor and the signed distance of its row from the top of the log. */
export function useReadingPlace(
  session: SessionStore,
  store: UiStateStore | undefined,
  rowKeyByEventId: ReadonlyMap<string, string>,
  hasLink: boolean,
): ReadingPlace | undefined {
  const held = session.heldValues.valueOf(PLACE, () => ({ current: undefined }));
  const [initial, setInitial] = useState(() => held.current);
  const [openedOnLink] = useState(hasLink);
  useEffect(() => {
    if (!store || initial !== undefined) return undefined;
    let left = false;
    void store.readOutcome(session.sessionId, KEY).then((outcome) => {
      if (left || outcome.outcome === "failed") return;
      const value = outcome.outcome === "absent" ? undefined : outcome.record.value;
      const point = isWireRecord(value) ? value["anchor"] : undefined;
      const cursor = isWireRecord(point) ? point["cursor"] : undefined;
      const offset = isWireRecord(point) ? point["offset"] : undefined;
      held.current =
        typeof cursor === "string" &&
        isIdentifierShaped(cursor) &&
        typeof offset === "number" &&
        Number.isFinite(offset)
          ? { cursor, offset }
          : null;
      setInitial(held.current);
    });
    return () => {
      left = true;
    };
  }, [session, store, held, initial]);
  if (!store || initial === undefined) return undefined;

  return {
    saved: hasLink || openedOnLink ? undefined : (initial ?? undefined),
    keep: ({ mode, anchorPoint }) => {
      let next: SavedPoint | null = null;
      if (mode !== "following") {
        if (!anchorPoint) return;
        const event = session.readable
          .getState()
          .transcript.find(
            (each) => (rowKeyByEventId.get(each.id) ?? each.id) === anchorPoint.rowKey,
          );
        if (!event) return;
        next = { cursor: event.cursor, offset: anchorPoint.offsetWithinViewportPx };
      }
      if (held.current?.cursor === next?.cursor && held.current?.offset === next?.offset) return;
      const previous = held.current;
      held.current = next;
      void store
        .write(
          session.sessionId,
          KEY,
          "layout",
          next
            ? {
                anchor: { cursor: next.cursor, offset: next.offset },
              }
            : {},
        )
        .then((result) => {
          if (result.outcome === "refused" && held.current === next) held.current = previous;
        });
    },
  };
}

interface SavedPoint {
  readonly cursor: string;
  readonly offset: number;
}
