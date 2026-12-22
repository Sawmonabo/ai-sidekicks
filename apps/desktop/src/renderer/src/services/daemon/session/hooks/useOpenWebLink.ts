import { useCallback } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon } from "../../reply.js";

/** Output links open local servers in Preview. In a reply the modifier chooses Preview. */
export function useOpenWebLink(
  bridge: PlatformBridge,
  frameStore: WindowStore,
  session: SessionStore | undefined,
): (address: URL, inPreview?: boolean) => Promise<Refusal | undefined> {
  return useCallback(
    async (address: URL, inPreview = isLocal(address)) => {
      if (inPreview && session && session.snapshot().shape !== "chat") {
        const sessionId = session.sessionId as SessionId;
        const reply = await callDaemon(bridge, "preview.page.open", {
          sessionId,
          target: { kind: "address", address: address.href },
        });
        if (reply.status === "refused") return reply.refusal;
        frameStore.paneOpenRequests.request({ sessionId, address: { kind: "browser" } });
        return undefined;
      }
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

function isLocal(address: URL): boolean {
  const host = address.hostname;
  return (
    host === "localhost" ||
    host === "localhost." ||
    host === "[::1]" ||
    host === "[::]" ||
    host === "0.0.0.0" ||
    /^127(?:\.\d+){3}$/u.test(host)
  );
}
