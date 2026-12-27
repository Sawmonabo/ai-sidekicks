import type { BrowserBackSteps } from "#renderer/hooks/useBrowserBack.js";
import { hasKeyboardOverlay, isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { DEFAULT_ROUTE, formatRoute } from "#renderer/routing/routes.js";
import { isViewRoute } from "#renderer/store/window/layout/views.js";
import { isScreenBehindList, type WindowStore } from "#renderer/store/window/store.js";

// Keep one previous entry without any machine's session address. Moving inside the app
// replaces the top entry. A Back restores it before a queued hashchange can reach the router.
const BEFORE = "sidekicks-before";
const CURRENT = "sidekicks-current";

/** Install the browser's one Back step. Reload and a second mount reuse the same pair. */
export function bindBrowserBack(
  owner: Window,
  frame: WindowStore,
  steps: BrowserBackSteps,
): () => void {
  const { history, location } = owner;
  if (history.state !== CURRENT) {
    const current = location.href;
    const before = new URL(current);
    before.hash = "";
    history.replaceState(BEFORE, "", before);
    history.pushState(CURRENT, "", current);
  }
  const back = (event: PopStateEvent): void => {
    if (event.state !== BEFORE) return;
    const shown = new URL(location.href);
    shown.hash = formatRoute(frame.getState().route);
    history.pushState(CURRENT, "", shown);
    // At the Sessions list itself Back belongs to the browser again.
    if (!stepBack(owner, frame, steps)) history.go(-2);
  };
  owner.addEventListener("popstate", back);
  return () => owner.removeEventListener("popstate", back);
}

/** Publish a browser route without accumulating visits ahead of the dismissal step. */
export function replaceBrowserAddress(owner: Window, hash: string): void {
  owner.history.replaceState(CURRENT, "", hash);
}

function stepBack(owner: Window, frame: WindowStore, steps: BrowserBackSteps): boolean {
  const { document } = owner;
  if (
    hasKeyboardOverlay(document) ||
    [...document.querySelectorAll('.meridian-overlay [role="listbox"]')].some(isVisibleKeyTarget)
  ) {
    // Base UI listens on the document. Consume the key before delivery, with no field
    // target or bubbling to the window, so no command or typing action can take it.
    const close = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
    close.preventDefault();
    document.dispatchEvent(close);
    return true;
  }
  const state = frame.getState();
  if (state.isModalDialogOpen || steps.dismiss()) return true;
  if (state.newSessionPicker) {
    frame.toggleNewSessionPicker();
    return true;
  }
  if (state.sessionsTrackList === "notifications") {
    frame.toggleSessionsTrackList("notifications");
    return true;
  }
  if (isScreenBehindList(state)) {
    if (isViewRoute(state.route) || state.route.kind === "sessions") return false;
    frame.toggleSessionsTrackList("sessions");
    return true;
  }
  const detail = [...document.querySelectorAll<HTMLButtonElement>(".meridian-screen-back")].find(
    isVisibleKeyTarget,
  );
  if (detail) {
    detail.click();
    return true;
  }
  if (state.route.kind === "sessions" && state.sessionsTrackList === "sessions") return false;
  frame.navigate(DEFAULT_ROUTE, {
    afterCommit: () => {
      if (frame.getState().sessionsTrackList !== "sessions")
        frame.toggleSessionsTrackList("sessions");
    },
  });
  return true;
}
