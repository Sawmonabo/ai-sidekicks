import type { McpSubscribeEmission } from "@ai-sidekicks/contracts/mcp/event";
import { payloadOf } from "#renderer/store/session/entities/vocabulary.js";
import { MCP_NOTICE_STREAM } from "#shared/daemon/streams.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";
import type { ListMcpInventory, SubscribeMcpInventoryChanges } from "./inventory.js";

/** Reopen the server status feed across a reconnect, then read everything missed in the gap. */
export function inventoryCallsOver(bridge: PlatformBridge): {
  readonly listInventory: ListMcpInventory;
  readonly subscribeInventoryChanges: SubscribeMcpInventoryChanges;
} {
  return {
    listInventory: async (signal, probe) =>
      unwrapDaemonReply(
        await callDaemon(bridge, "mcp.server.list", probe ? { refresh: true } : {}, { signal }),
      ),
    subscribeInventoryChanges: (onChange, onSignIn, onPaused) =>
      openReopeningSubscription<McpSubscribeEmission>({
        signal: bridge.transportReconnect,
        subject: MCP_NOTICE_STREAM,
        open: (deliver, onEnded) =>
          bridge.daemon.subscribe(MCP_NOTICE_STREAM, {}, deliver, onEnded),
        firstOpenFailure: onPaused ? "refuseAndRetry" : "rethrow",
        onReopenRefusal: (refusal) => onPaused?.(refusal !== undefined),
        onFrame: (frame) => {
          if ("payload" in frame) {
            const completion = payloadOf(frame, "mcp.server.signIn.completed");
            if (completion) onSignIn?.(completion);
          }
          onChange();
        },
        onReopened: onChange,
      }),
  };
}
