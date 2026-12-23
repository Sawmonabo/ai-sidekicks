import type { PaneAddressOf } from "#renderer/routing/panes/address.js";
import { openSessionPane } from "#renderer/store/window/open-session-pane.js";
import type { PaneOpenRequest } from "#renderer/store/window/pane-open-requests.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** Reuse the session's pane. A scratch conversation must enter Sessions before opening it. */
export function openAgentsPane(
  frameStore: WindowStore,
  sessionId: string,
  entity?: PaneAddressOf<"agents">["entity"],
): void {
  const request: PaneOpenRequest = {
    sessionId,
    address: { kind: "agents", entity },
  };
  if (frameStore.getState().route.kind === "sidekicks") {
    openSessionPane(frameStore, request, "scratch-sidekick");
  } else {
    frameStore.paneOpenRequests.request(request);
  }
}
