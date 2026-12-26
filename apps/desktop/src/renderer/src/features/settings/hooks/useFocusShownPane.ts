// One pane at a time, opening a page hides the list and `‹ Settings` hides the page, so whatever
// held focus is hidden with it and focus would fall to the document. The pane taking its place
// takes focus instead: a page its heading, the list its open entry. Widening removes only Back.

import { useCallback, useLayoutEffect, useRef } from "react";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";

/** Which of the two panes the screen shows. */
export type SettingsShownPane = "both" | "list" | "page";

/** The two panes and which of them shows. */
export interface FocusShownPaneOptions {
  readonly listPane: HTMLElement | null;
  readonly pagePane: HTMLElement | null;
  readonly shownPane: SettingsShownPane;
}

/** Follow the outgoing pane's focus and track Back until the list replaces it. */
export function useFocusShownPane(
  options: FocusShownPaneOptions,
): React.RefCallback<HTMLButtonElement> {
  const { listPane, pagePane, shownPane } = options;
  const back = useRef<HTMLButtonElement | null>(null);
  const lostBackFocus = useRef(false);
  const backRef = useCallback<React.RefCallback<HTMLButtonElement>>((button) => {
    back.current = button;
    if (!button) return;
    return () => {
      lostBackFocus.current = button.ownerDocument.activeElement === button;
      back.current = null;
    };
  }, []);
  const previousShownPane = useRef(shownPane);
  useLayoutEffect(() => {
    const wasShown = previousShownPane.current;
    previousShownPane.current = shownPane;
    const restoreBack = lostBackFocus.current;
    lostBackFocus.current = false;
    if (
      shownPane === wasShown ||
      (shownPane === "both" && !restoreBack) ||
      !listPane ||
      !pagePane
    ) {
      return;
    }
    const { ownerDocument } = listPane;
    // Keep any still-visible focus. The rail itself can disappear at the fold.
    if (
      ownerDocument.activeElement !== ownerDocument.body &&
      isVisibleKeyTarget(ownerDocument.activeElement)
    ) {
      return;
    }
    if (shownPane === "page") {
      // Returning to a scrolled page must not bring its heading back to the top.
      const heading = pagePane.querySelector<HTMLElement>(".meridian-settings__page-heading");
      const target =
        heading && heading.getBoundingClientRect().top >= pagePane.getBoundingClientRect().top
          ? heading
          : back.current;
      if (isVisibleKeyTarget(target)) target?.focus({ preventScroll: true });
      return;
    }
    // The list stays drawn but inert under search hits, so return to the search field then.
    const entry = listPane.querySelector<HTMLElement>(
      '.meridian-settings__page-entry[tabindex="0"]',
    );
    const target = isVisibleKeyTarget(entry) ? entry : listPane.querySelector("input");
    if (isVisibleKeyTarget(target)) target?.focus();
  }, [listPane, pagePane, shownPane]);
  return backRef;
}
