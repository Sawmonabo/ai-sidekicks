import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { openSessionPane } from "#renderer/store/window/open-session-pane.js";
import type { PaneOpenRequest } from "#renderer/store/window/pane-open-requests.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** Reuse the session's pane. A scratch conversation must enter Sessions before opening it. */
export function openAgentsPane(
  frameStore: WindowStore,
  sessionId: string,
  link?: ChildRunLink,
): void {
  const request: PaneOpenRequest = {
    sessionId,
    address: {
      kind: "agents",
      entity: link === undefined ? undefined : { kind: "run", id: link.childRunId },
    },
  };
  if (frameStore.getState().route.kind === "sidekicks") {
    openSessionPane(frameStore, request, "scratch-sidekick");
  } else {
    frameStore.paneOpenRequests.request(request);
  }
}
