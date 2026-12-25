import { useCallback, useEffect, useRef } from "react";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import type { PaneLayoutStore } from "../store.js";

/** What the hook binds: this screen's layout, the window's held request, and the session shown. */
export interface PaneOpenRequestsOptions {
  readonly layout: PaneLayoutStore;
  readonly requests: PaneOpenRequests;
  readonly sessionId: string | undefined;
}

/**
 * Open the pane another screen asked this session's layout for, never before the saved
 * arrangement has landed, so the restore cannot treat it as the person's edit or drop it. Returns
 * the call the persistence hook makes when its restore lands; a request arriving after that is
 * opened at once.
 */
export function usePaneOpenRequests(
  options: PaneOpenRequestsOptions,
): (restoredSessionId: string) => void {
  const { layout, requests, sessionId } = options;
  const paneWindows = useLatestRef(useSessionViews().paneWindows);
  // The session whose arrangement this layout last restored; a session switch re-reads the
  // record, so arrivals wait again until that read lands.
  const restoredSessionIdRef = useRef<string | undefined>(undefined);

  useEffect(() => {
    restoredSessionIdRef.current = undefined;
  }, [layout, sessionId]);

  useEffect(() => {
    if (!sessionId) return;
    let previous = layout.snapshot().panes;
    return layout.subscribe(({ panes }) => {
      if (previous === panes) return;
      // Both the pane's close control and its keyboard shortcut remove it here.
      const closed = previous.some(
        (pane) =>
          (pane.kind === "diff" || pane.kind === "file") &&
          !panes.some((next) => next.paneId === pane.paneId),
      );
      previous = panes;
      if (closed && restoredSessionIdRef.current === sessionId) requests.cancelFileOpen(sessionId);
    });
  }, [layout, requests, sessionId]);

  useEffect(
    () =>
      requests.onArrival((request) => {
        if (request.sessionId === sessionId && restoredSessionIdRef.current === sessionId) {
          openHeldPane(layout, requests, request.sessionId);
        }
      }),
    [layout, requests, sessionId],
  );

  return useCallback(
    (restoredSessionId: string) => {
      for (const pane of layout.snapshot().panes) {
        if (paneWindows.current?.isDetached(pane.kind)) layout.close(pane.paneId);
      }
      restoredSessionIdRef.current = restoredSessionId;
      openHeldPane(layout, requests, restoredSessionId);
    },
    [layout, requests, paneWindows],
  );
}

function openHeldPane(
  layout: PaneLayoutStore,
  requests: PaneOpenRequests,
  sessionId: string,
): void {
  const request = requests.takeRequest(sessionId);
  if (!request) return;
  const id = layout.open(request.address, { restoreFocus: request.restoreFocus });
  if (request.returnToEnd) {
    if (request.address.kind === "terminal") layout.placeTerminal("below");
    else layout.reorderPane(id, layout.snapshot().panes.length);
  }
}
