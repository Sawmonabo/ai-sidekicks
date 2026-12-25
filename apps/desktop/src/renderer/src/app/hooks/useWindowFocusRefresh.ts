// Window focus as a refresh reason, bound once per window so no view arms a listener of its own.
//
// The re-read rides the transition into focus, not the event: a window that never lost focus
// missed nothing, so re-reading on every focus event would be wasted work.
// The store's `isWindowFocused` holds whether the window was focused, so no second copy is kept.
// A destination's listener would stop hearing the transition once a person navigated away.

import { useLayoutEffect } from "react";

import { documentReportsWindowFocus, type WindowStore } from "#renderer/store/window/store.js";
import type { SessionStoreRegistry } from "#renderer/store/session/registry.js";

/**
 * Arm `ownerWindow`'s focus transition for the frame's lifetime.
 *
 * Both edges are bound together: the blur is what makes a focus a transition worth a re-read.
 */
export function useWindowFocusRefresh(
  frameStore: WindowStore,
  sessionStoreRegistry: SessionStoreRegistry,
  ownerWindow: Window,
): void {
  useLayoutEffect(() => {
    const onFocus = (): void => {
      if (frameStore.getState().isWindowFocused) {
        return;
      }
      frameStore.setWindowFocused(true);
      sessionStoreRegistry.requestRefreshOfEverySession("window-focus");
    };
    const onBlur = (): void => {
      frameStore.setWindowFocused(false);
    };
    const reconcile = (): void => {
      if (documentReportsWindowFocus(ownerWindow.document)) onFocus();
      else onBlur();
    };
    ownerWindow.addEventListener("focus", onFocus);
    ownerWindow.addEventListener("blur", onBlur);
    ownerWindow.document.addEventListener("visibilitychange", reconcile);
    reconcile();
    return () => {
      ownerWindow.removeEventListener("focus", onFocus);
      ownerWindow.removeEventListener("blur", onBlur);
      ownerWindow.document.removeEventListener("visibilitychange", reconcile);
    };
  }, [frameStore, sessionStoreRegistry, ownerWindow]);
}
