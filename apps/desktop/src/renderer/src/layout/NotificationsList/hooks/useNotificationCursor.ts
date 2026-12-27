import { useLayoutEffect, useRef, useState } from "react";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import {
  clampedRowIndex,
  movedRowIndex,
  WINDOWED_ROW_MOVE_BY_KEY,
} from "#renderer/hooks/useWindowedRovingIndex.js";
import { isEditableTarget, isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { revealInColumn } from "#renderer/lib/scroll/chokepoint.js";
import type { BellReading } from "#renderer/store/attention/bell.js";

/**
 * The two groups share a cursor. Keep its entry through a reorder, or its place if
 * that entry goes away. A read may replace the focused control without firing blur.
 */
export function useNotificationCursor(
  reading: BellReading,
  canOpen: boolean,
  firstEntryRef: React.RefObject<HTMLElement | null> | undefined,
  close: () => void,
): NotificationCursor {
  const list = useRef<HTMLDivElement>(null);
  const scroll = useDrawOverlayScrollbar(list);
  const opening = useRef(firstEntryRef === undefined);
  const owned = useRef<HTMLElement | undefined>(undefined);
  const position = useRef(0);
  const [activeId, setActiveId] = useState<string>();

  useLayoutEffect(() => {
    const box = list.current;
    if (!box) return;
    const visible = isVisibleKeyTarget(box);
    let primary: HTMLElement | undefined;
    const retry =
      reading.phase === "failed" || (reading.phase === "read" && reading.failures?.length)
        ? box.querySelector("button")
        : null;
    const rows = entryActions(box, visible);
    if (firstEntryRef) firstEntryRef.current = rows[0] ?? retry ?? box;
    // A retry can temporarily replace both groups. Only a settled list can
    // tell us the previous entry is gone.
    if (reading.phase === "read") {
      const index = rows.findIndex((button) => entryId(button) === activeId);
      position.current = index < 0 ? clampedRowIndex(position.current, rows.length) : index;
      primary = rows[position.current];
      const id = primary && entryId(primary);
      if (id !== activeId) setActiveId(id);
    }

    const doc = box.ownerDocument;
    const focused = doc.activeElement;
    const lost = focused === doc.body && owned.current?.isConnected === false;
    const takeFocus = opening.current || focused === box || lost;
    opening.current = false;
    if (visible && takeFocus) {
      // During loading or an empty result the scroller holds focus for the first
      // entry or the retry. Tabbing away gives up that claim.
      focusInList(box, primary ?? retry ?? box);
    } else if (visible && focused && box.contains(focused)) {
      revealInColumn(box, focused, "row-reveal");
    }
    return () => {
      if (firstEntryRef) firstEntryRef.current = null;
    };
  }, [reading, canOpen, activeId, firstEntryRef]);

  function onKeyDown(event: React.KeyboardEvent<HTMLElement>): void {
    const box = list.current;
    if (
      !box ||
      event.defaultPrevented ||
      event.nativeEvent.isComposing ||
      event.metaKey ||
      event.ctrlKey ||
      event.altKey ||
      event.shiftKey ||
      !event.currentTarget.contains(event.target as Node) ||
      !isVisibleKeyTarget(box) ||
      isEditableTarget(event.target)
    )
      return;
    if (event.key === "Escape") {
      event.preventDefault();
      if (!event.repeat) close();
      return;
    }
    const direction = WINDOWED_ROW_MOVE_BY_KEY[event.key];
    if (!direction) return;
    const rows = entryActions(box, true);
    if (rows.length === 0) return;
    const id = entryId(event.target as HTMLElement);
    const from = rows.findIndex((button) => entryId(button) === id);
    const next = movedRowIndex(direction, from, rows.length, false);
    event.preventDefault();
    const target = rows[next];
    if (target) focusInList(box, target);
  }

  return {
    activeId,
    onKeyDown,
    scrollProps: {
      ref: scroll,
      onFocusCapture: (event) => {
        owned.current = event.target;
        const id = entryId(event.target);
        if (id === undefined) return;
        // Moving sideways to What's new keeps the same cursor. The reader
        // might have scrolled its row out of sight since the last key.
        if (id === activeId) revealInColumn(event.currentTarget, event.target, "row-reveal");
        else setActiveId(id);
      },
      onBlurCapture: (event) => {
        const { target } = event;
        // Removal can also fire blur during the commit. Wait for the new
        // projection's layout effect before retiring a focus with no successor.
        queueMicrotask(() => {
          if (owned.current === target && target.ownerDocument.activeElement !== target)
            owned.current = undefined;
        });
      },
    },
  };
}

const ENTRY_SELECTOR = "li[data-notification-id]";

interface NotificationCursor {
  readonly activeId: string | undefined;
  readonly onKeyDown: React.KeyboardEventHandler<HTMLElement>;
  readonly scrollProps: React.HTMLAttributes<HTMLDivElement> & React.RefAttributes<HTMLDivElement>;
}

/** Each mounted row delegates to its first action, which can be What's new alone. */
function entryActions(box: HTMLElement, visible: boolean): HTMLElement[] {
  const actions: HTMLElement[] = [];
  for (const row of box.querySelectorAll(ENTRY_SELECTOR)) {
    const action = row.querySelector<HTMLElement>(
      ':is(button, a[href]):not(:disabled, [aria-disabled="true"])',
    );
    // An inert frame still needs a tab stop once the modal gives focus back.
    if (action && (!visible || isVisibleKeyTarget(action))) actions.push(action);
  }
  return actions;
}

function entryId(element: HTMLElement): string | undefined {
  return element.closest<HTMLElement>(ENTRY_SELECTOR)?.dataset["notificationId"];
}

function focusInList(box: HTMLElement, target: HTMLElement): void {
  if (target !== box.ownerDocument.activeElement) target.focus({ preventScroll: true });
  else if (target !== box) revealInColumn(box, target, "row-reveal");
}
