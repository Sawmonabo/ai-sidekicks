import { useLayoutEffect, useRef } from "react";
import { prefersReducedMotion } from "#renderer/lib/reduced-motion.js";
import { announceScriptedMotion } from "#renderer/lib/scripted-motion.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { CHROME_SETTLE_EASING, MOTION_DURATIONS_MS } from "#renderer/styles/motion.js";
import type { SessionListOrder } from "../rows/session-list-order.js";

const ROW_GLIDE = "session-row-glide";

/** Follow mounted rows through a real reorder, ignoring scrolling and changes in fit. */
export function useSessionListMotion(
  list: React.RefObject<HTMLUListElement | null>,
  order: SessionListOrder,
  capacity: number,
  ready: boolean,
): void {
  const previous = useRef<Layout | undefined>(undefined);
  useLayoutEffect(() => {
    const content = list.current;
    const view = content?.ownerDocument.defaultView;
    if (!content || !view || !ready) {
      previous.current = undefined;
      return;
    }
    const before = previous.current;
    const { indexes, items } = order;
    const moved =
      before &&
      before.capacity === capacity &&
      before.indexes !== indexes &&
      (before.indexes.size !== items.length ||
        items.some(({ key }, index) => before.indexes.get(key) !== index)) &&
      !prefersReducedMotion(view);

    // Read every start before writing. offsetTop is in list space even while the
    // column scrolls or an earlier glide is still playing on the compositor.
    const starts = new Map<string, number>();
    const changes: { element: HTMLElement; shift?: number }[] = [];
    for (const element of content.querySelectorAll<HTMLElement>(
      `:scope > li[${WINDOWED_ROW_INDEX_ATTRIBUTE}]`,
    )) {
      const index = Number(element.getAttribute(WINDOWED_ROW_INDEX_ATTRIBUTE));
      const { key } = items[index]!;
      const start = element.offsetTop;
      starts.set(key, start);
      if (!moved) continue;
      const from = before.starts.get(key);
      if (from !== undefined && from !== start) {
        changes.push({ element, shift: from - start });
      } else if (!before.indexes.has(key)) {
        changes.push({ element });
      }
    }
    previous.current = { indexes, starts, capacity };
    const timing = { duration: MOTION_DURATIONS_MS["motion-settle"], easing: CHROME_SETTLE_EASING };
    for (const { element, shift } of changes) {
      if (shift === undefined) {
        element.animate({ opacity: [0, 1] }, timing);
      } else {
        // A second move starts with whatever offset the first still has to settle.
        element.animate(
          { transform: [`translateY(${String(shift)}px)`, "none"] },
          { ...timing, id: ROW_GLIDE, composite: "add" },
        );
      }
    }
    if (changes.length) announceScriptedMotion(content);
  });
}

/** Flat reveals read the row's rectangle. Finish its glides without disturbing a fade or dot. */
export function settleSessionRow(row: HTMLElement): void {
  for (const animation of row.getAnimations?.() ?? []) {
    if (animation.id === ROW_GLIDE) animation.finish();
  }
}

interface Layout {
  readonly indexes: SessionListOrder["indexes"];
  readonly starts: ReadonlyMap<string, number>;
  readonly capacity: number;
}
