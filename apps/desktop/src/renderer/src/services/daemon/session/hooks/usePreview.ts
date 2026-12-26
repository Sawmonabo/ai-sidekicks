import { useCallback, useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { currentPreview, watchPreview, type PreviewReading } from "../preview.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** The header and pane share the reading used to reopen a saved Preview. */
export function usePreview(
  bridge: PlatformBridge,
  session: SessionStore | undefined,
): PreviewReading {
  const id = session?.sessionId as SessionId | undefined;
  const subscribe = useCallback(
    (listener: () => void) => (id ? watchPreview(bridge, id, listener) : () => undefined),
    [bridge, id],
  );
  return useSyncExternalStore(subscribe, () => currentPreview(bridge, id));
}
