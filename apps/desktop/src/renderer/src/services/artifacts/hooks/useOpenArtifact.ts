import { sessionRoute } from "#renderer/routing/readers.js";
import { useCallback } from "react";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import type { ArtifactRequest } from "#renderer/store/window/pane-open-requests.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** Keep the conversation visible for a file, and give a plan or picture the session column. */
export function useOpenArtifact(frameStore: WindowStore): (request: ArtifactRequest) => void {
  const bridge = usePlatformBridge();
  return useCallback(
    (request) => {
      const { sessionId, artifactId, name, mimeType, plan } = request;
      if (
        plan === true ||
        mimeType?.startsWith("image/") === true ||
        mimeType === "application/pdf"
      ) {
        const open = (): void => frameStore.paneOpenRequests.openArtifact(request);
        if (frameStore.getState().detachedPane === undefined) open();
        else
          frameStore.navigate(sessionRoute(sessionId, undefined), {
            afterCommit: open,
            pressedControl: name,
          });
      } else {
        const directory = sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge));
        const isChat = listedSessionOf(directory, sessionId)?.shape === "chat";
        const entity = { kind: "artifact", id: artifactId, name, line: request.line } as const;
        frameStore.paneOpenRequests.request({
          sessionId,
          address: isChat ? { kind: "file", entity } : { kind: "diff", entity },
          restoreFocus: request.restoreFocus,
        });
      }
    },
    [frameStore, bridge],
  );
}
