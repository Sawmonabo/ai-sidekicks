// A route that names a session the background service no longer holds (an address, a banner, a
// notification) does not leave the window on a frame that will never fill: once the session's read
// answers that it is gone, the window steps back to the screen shown before, or moves to its start
// screen when it was opened at that session, and says so there. The registry closes the gone
// session once no screen shows it.

import { useEffect } from "react";

import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { canOpenSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { type SessionStoreRegistry } from "#renderer/store/session/registry.js";
import { type WindowStore } from "#renderer/store/window/store.js";

/**
 * Move this window off the session its route names once that session's read says it is gone:
 * back to the screen shown before, or to its start screen when nothing was shown before.
 */
export function useGoneSessionReturn(
  frameStore: WindowStore,
  registry: SessionStoreRegistry,
): void {
  const { directory } = useAttention();
  const layout = useWindowStore(frameStore, (state) => state.layout);
  useEffect(() => {
    if (directory.status !== "served") return;
    for (const { route, wasRestored } of layout.views) {
      if (!wasRestored || route.kind !== "session") continue;
      const entry = listedSessionOf(directory, route.sessionId);
      if (
        !entry ||
        entry.state === "archived" ||
        entry.state === "closed" ||
        !canOpenSession(entry)
      ) {
        frameStore.dropSessionView(route.sessionId);
        if (!entry) registry.close(route.sessionId);
      }
    }
  }, [directory, frameStore, layout, registry]);
  useEffect(
    () =>
      registry.subscribeToReadFailures((sessionId) => {
        if (registry.isGone(sessionId)) {
          if (frameStore.getState().detachedPane) {
            if (frameStore.activeSessionId === sessionId) frameStore.dropSessionView(sessionId);
          } else {
            frameStore.leaveGoneSession(sessionId);
          }
        }
      }),
    [frameStore, registry],
  );
}
