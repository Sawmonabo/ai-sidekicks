import { useCallback } from "react";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { PaneLayoutActReach } from "../acts.js";

/** A detached Inspector already has its checkout. Raise it without asking for another one. */
export function useReadInspectedCheckout(
  sessionId: string | undefined,
): PaneLayoutActReach["readInspectedCheckout"] {
  const bridge = usePlatformBridge();
  const paneWindows = useLatestRef(useSessionViews().paneWindows);
  return useCallback(
    async (signal?: AbortSignal): ReturnType<PaneLayoutActReach["readInspectedCheckout"]> => {
      const address = paneWindows.current?.detachedAddress("inspector");
      if (address?.kind === "inspector") return { status: "served", value: address.entity };
      if (sessionId === undefined) return { status: "served", value: undefined };
      return readSessionWorkspace(bridge, sessionId, signal ? { signal } : undefined);
    },
    [bridge, paneWindows, sessionId],
  );
}
