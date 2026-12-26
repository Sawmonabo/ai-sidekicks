import { useCallback, useLayoutEffect, useMemo, useRef } from "react";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import type { PaneLayoutStore } from "../store.js";
import type { PaneLayoutActs } from "../acts.js";
import type { InspectorTarget } from "../mounted.js";

/** A session owns its command address before its directory entry loads. */
export interface SessionInspector extends InspectorTarget {
  readonly bind: (open: PaneLayoutActs["openInspector"]) => () => void;
  readonly leave: () => void;
}

/** Hold all entry points until this session's saved arrangement has landed. */
export function usePaneOpenRequests({
  layout,
  requests,
  sessionId,
}: {
  readonly layout: PaneLayoutStore;
  readonly requests: PaneOpenRequests;
  readonly sessionId: string | undefined;
}): {
  readonly onRestored: (sessionId: string) => void;
  readonly inspector: SessionInspector | undefined;
} {
  const views = useSessionViews();
  const paneWindows = useLatestRef(views.paneWindows);
  const restored = useRef<string | undefined>(undefined);
  const receive = useRef<PaneLayoutActs["openInspector"] | undefined>(undefined);
  const inspector = useMemo<SessionInspector | undefined>(
    () =>
      sessionId === undefined
        ? undefined
        : {
            sessionId,
            leave: () => requests.retireInspector(sessionId),
            bind: (open) => {
              receive.current = open;
              return () => {
                receive.current = undefined;
              };
            },
            request: (origin) =>
              requests.request({
                sessionId,
                address: {
                  kind: "inspect-session",
                  action: origin === "shortcut" ? "toggle" : "open",
                },
              }),
          },
    [requests, sessionId],
  );

  useLayoutEffect(() => {
    if (sessionId === undefined) return;
    let previous = layout.snapshot();
    const stop = layout.subscribe((state) => {
      const before = previous;
      previous = state;
      const { panes, focusedPaneId } = state;
      // Only a direct open changes lastOpened. Restore can move focus while it
      // fills the row, but it must not supersede a press waiting for that row.
      if (
        (before.lastOpened !== state.lastOpened ||
          (restored.current === sessionId && focusedPaneId !== before.focusedPaneId)) &&
        !panes.some((pane) => pane.kind === "inspector" && pane.paneId === focusedPaneId)
      )
        requests.retireInspector(sessionId);
      if (before.panes === panes || restored.current !== sessionId) return;
      for (const pane of before.panes) {
        if (panes.some((next) => next.paneId === pane.paneId)) continue;
        if (pane.kind === "inspector") requests.retireInspector(sessionId);
        if (pane.kind === "diff" || pane.kind === "file") requests.cancelFileOpen(sessionId);
      }
    });
    const release = requests.onArrival((request) => {
      if (request.sessionId !== sessionId) return;
      if (restored.current === sessionId)
        openHeldPane(layout, requests, sessionId, receive.current);
    });
    return () => {
      stop();
      release();
      restored.current = undefined;
      requests.retireInspector(sessionId, true);
    };
  }, [layout, requests, sessionId]);

  useLayoutEffect(() => {
    if (views.isFocused || !sessionId) return;
    requests.retireInspector(sessionId);
  }, [views.isFocused, requests, sessionId]);

  const commandTarget = useRef(views.isCommandTarget);
  useLayoutEffect(() => {
    if (commandTarget.current && !views.isCommandTarget && sessionId) {
      requests.retireInspector(sessionId);
    }
    commandTarget.current = views.isCommandTarget;
  }, [views.isCommandTarget, requests, sessionId]);

  const onRestored = useCallback(
    (id: string) => {
      for (const pane of layout.snapshot().panes) {
        if (paneWindows.current?.detachedAddress(pane.kind)) layout.close(pane.paneId);
      }
      restored.current = id;
      openHeldPane(layout, requests, id, views.isFocused ? receive.current : undefined);
    },
    [layout, requests, paneWindows, views.isFocused],
  );
  return { onRestored, inspector };
}

function openHeldPane(
  layout: PaneLayoutStore,
  requests: PaneOpenRequests,
  sessionId: string,
  inspect: PaneLayoutActs["openInspector"] | undefined,
): void {
  const request = requests.takeRequest(sessionId);
  if (!request) return;
  if (request.address.kind === "inspect-session") {
    if (!inspect) return;
    const { action } = request.address;
    const docked = layout.snapshot().panes.find((pane) => pane.kind === "inspector");
    if (action === "close" || (action === "toggle" && docked)) {
      if (docked) layout.close(docked.paneId);
      return;
    }
    inspect({
      signal: requests.beginInspectorRead(sessionId),
      onResolved: (address) => {
        if (address) requests.request({ ...request, address });
        else requests.retireInspector(sessionId);
      },
    });
    return;
  }
  const id = layout.open(request.address, { restoreFocus: request.restoreFocus });
  if (request.returnToEnd) {
    if (request.address.kind === "terminal") layout.placeTerminal("below");
    else layout.reorderPane(id, layout.snapshot().panes.length);
  }
}
