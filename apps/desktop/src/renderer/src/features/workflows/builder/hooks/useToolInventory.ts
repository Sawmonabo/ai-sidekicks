import { useRef, useState } from "react";
import {
  createMcpInventoryRead,
  type McpInventory,
} from "#renderer/services/daemon/mcp/inventory.js";
import { inventoryCallsOver } from "#renderer/services/daemon/mcp/methods.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { WorkflowReadSources } from "../../reading.js";

/** A probe belongs to one explicit refresh, never to a focus, reconnect or timed retry. */
export function useToolInventory({ bridge, clock }: WorkflowReadSources): {
  readonly state: PushDrivenReadState<McpInventory>;
  readonly paused: boolean;
  readonly probing: boolean;
  readonly probe: () => void;
  readonly retry: () => void;
} {
  const [paused, setPaused] = useState(false);
  const [probing, setProbing] = useState(false);
  const requested = useRef(false);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    undefined,
    () => {
      const calls = inventoryCallsOver(bridge);
      return createMcpInventoryRead({
        clock,
        subscribeInventoryChanges: (onChange) =>
          calls.subscribeInventoryChanges(onChange, undefined, setPaused),
        listInventory: async (signal) => {
          if (!requested.current) return calls.listInventory(signal);
          requested.current = false;
          try {
            return await calls.listInventory(signal, true);
          } finally {
            setProbing(false);
          }
        },
      });
    },
  );
  return {
    state,
    paused,
    probing,
    probe: () => {
      requested.current = true;
      setProbing(true);
      read.refresh("user-request");
    },
    retry: () => read.refresh("user-request"),
  };
}
