import { useCallback } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { isLocalServer } from "#renderer/lib/text/printed-address.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon } from "../../reply.js";

/** A remote loopback belongs to the session, even on an ordinary press. Local replies
 * still use the modifier to choose Preview over the system browser. */
export function useOpenWebLink(
  bridge: PlatformBridge,
  frameStore: WindowStore,
  session: SessionStore | undefined,
): (address: URL, inPreview?: boolean) => Promise<Refusal | undefined> {
  return useCallback(
    async (address: URL, inPreview = isLocalServer(address)) => {
      const remoteLoopback = !!bridge.remote && isLocalServer(address);
      if (bridge.remote?.view.aborted) return undefined;
      if ((inPreview || remoteLoopback) && session && session.snapshot().shape !== "chat") {
        const sessionId = session.sessionId as SessionId;
        const reply = await callDaemon(bridge, "preview.page.open", {
          sessionId,
          target: { kind: "address", address: address.href },
        });
        if (reply.status === "refused") return reply.refusal;
        if (bridge.remote?.view.aborted) return undefined;
        frameStore.paneOpenRequests.request({ sessionId, address: { kind: "browser" } });
        return undefined;
      }
      if (remoteLoopback)
        return refuse(
          "web-link",
          "open-external-failed",
          "Preview needs a project session to open this computer’s local address.",
        );
      try {
        await bridge.native.openExternal(address.href);
        return undefined;
      } catch (failure) {
        return normalizeWireRejection("web-link", failure, {
          code: "open-external-failed",
          detail: "Couldn't open the browser.",
        });
      }
    },
    [bridge, frameStore, session],
  );
}
