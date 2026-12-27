import { useCallback } from "react";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { sessionRoute } from "#renderer/routing/readers.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { selectSessionShape } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ArtifactRequest } from "#renderer/store/window/pane-open-requests.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** These documents have a reader in the conversation even when the session has no panes. */
export function hasDocumentReader(request: Pick<ArtifactRequest, "plan" | "mimeType">): boolean {
  return (
    request.plan === true ||
    request.mimeType?.startsWith("image/") === true ||
    request.mimeType === "application/pdf"
  );
}

/** Keep the conversation visible for a file, and give a plan or picture the session column. */
export function useOpenArtifact(
  frameStore: WindowStore,
  session: SessionStore | undefined,
): (request: ArtifactRequest, pane?: "file") => void {
  const bridge = usePlatformBridge();
  const current = useLatestRef({ frameStore, session });
  return useCallback(
    (request, pane) => {
      const { sessionId, artifactId, name } = request;
      // A press can finish after its view was handed another session.
      if (
        !session ||
        current.current.session !== session ||
        current.current.frameStore !== frameStore ||
        sessionId !== session.sessionId
      )
        return;
      if (hasDocumentReader(request)) {
        const open = (): void => frameStore.paneOpenRequests.openArtifact(request);
        if (frameStore.getState().detachedPane === undefined) open();
        else {
          const pending = frameStore.paneOpenRequests.beginFileOpen(sessionId);
          frameStore.navigate(sessionRoute(sessionId, undefined), {
            afterCommit: () => {
              if (!pending.signal.aborted) open();
            },
            afterCancel: pending.finish,
            pressedControl: name,
          });
        }
      } else {
        // A detached inspector can have a listing before its session finishes loading.
        const shape =
          selectSessionShape(session.snapshot()) ??
          listedSessionOf(sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge)), sessionId)
            ?.shape;
        if (!shape) return;
        // A second press opens the newest saved version again, even at the same line.
        const entity = {
          kind: "artifact",
          id: artifactId,
          name,
          line: request.line,
          visit: crypto.randomUUID(),
        } as const;
        frameStore.paneOpenRequests.request({
          sessionId,
          address:
            pane === "file" || shape === "chat"
              ? { kind: "file", entity }
              : { kind: "diff", entity },
          restoreFocus: request.restoreFocus,
        });
      }
    },
    [bridge, frameStore, session, current],
  );
}
