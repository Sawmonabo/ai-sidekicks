// How a screen with no pane layout of its own opens a pane: pane layouts live only inside the
// session screen, so the pane is opened in a named session's layout and the window moves there.

import type { WindowStore } from "./store.js";
import type { PaneOpenRequest } from "./pane-open-requests.js";

/**
 * Open a pane in a session's pane layout and move the window to that session, naming the control
 * pressed for it. The layout opens it once it has restored its saved arrangement, or
 * focuses the pane already showing that address; a move refused by a screen holding unsaved edits
 * opens no pane.
 */
export function openSessionPane(
  frameStore: WindowStore,
  request: PaneOpenRequest,
  pressedControl: string,
): void {
  frameStore.navigate(
    { kind: "session", sessionId: request.sessionId },
    {
      afterCommit: (destination) => {
        const { address } = request;
        if (address.kind !== "inspect-session") {
          frameStore.paneOpenRequests.request(request);
          return;
        }
        const route = destination.getState().route;
        destination.paneOpenRequests.request({
          ...request,
          address: { ...address, isCurrent: () => destination.getState().route === route },
        });
      },
      pressedControl,
    },
  );
}
