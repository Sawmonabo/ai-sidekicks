import { useMemo, useRef } from "react";
import type { McpServerSignInCompletedPayload } from "@ai-sidekicks/contracts/mcp/governance";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { Clock } from "#renderer/lib/clock.js";
import {
  useWindowTriggeredRead,
  type AlwaysOpenWindowTriggeredReadHold,
  type WindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { createMcpInventoryRead, missingSourceCount, type McpInventory } from "../mcp/inventory.js";
import { inventoryCallsOver } from "../mcp/methods.js";

/** Editors with several tool fields share a single read until the last field goes away. */
export function useToolInventory(
  options: InventoryOptions,
  enabled: boolean,
): WindowTriggeredReadHold<McpInventory> & InventoryActions;
/** Only an explicit check requests a probe. Focus, reconnect and retries use ordinary reads. */
export function useToolInventory(
  options: InventoryOptions,
): AlwaysOpenWindowTriggeredReadHold<McpInventory> & InventoryActions;
export function useToolInventory(
  options: InventoryOptions,
  enabled = true,
): WindowTriggeredReadHold<McpInventory> & InventoryActions {
  const { bridge, clock, operations, onSignIn } = options;
  const subject = useMemo(
    () => ({ calls: operations ?? inventoryCallsOver(bridge), visit: Symbol(), enabled }),
    [bridge, operations, enabled],
  );
  const { value: paused, publish: setPaused } = useSubjectScopedState(
    subject,
    undefined,
    () => false,
  );
  const { value: probeResult, publish: setProbeResult } = useSubjectScopedState<ProbeResult>(
    subject,
    undefined,
    () => "idle",
  );
  // A queued check belongs to this inventory, even if its bridge changes before the read starts.
  const requested = useRef<symbol | undefined>(undefined);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    subject,
    "inventory",
    () =>
      !subject.enabled
        ? undefined
        : createMcpInventoryRead({
            clock,
            subscribeInventoryChanges: (onChange) =>
              subject.calls.subscribeInventoryChanges(onChange, onSignIn, setPaused),
            listInventory: async (signal) => {
              if (requested.current !== subject.visit) {
                // A new inventory may include servers that weren't in the last check.
                setProbeResult((held) => (typeof held === "string" ? held : "idle"));
                return subject.calls.listInventory(signal);
              }
              requested.current = undefined;
              try {
                const inventory = await subject.calls.listInventory(signal, true);
                setProbeResult(missingSourceCount(inventory) > 0 ? "failed" : inventory);
                return inventory;
              } catch (error) {
                // A cached retry can restore the list without ever checking the connections.
                setProbeResult("failed");
                throw error;
              }
            },
          }),
    options.visible,
  );
  return {
    read,
    state,
    paused,
    // Announce the check only when the read has published that very reply.
    probeState:
      typeof probeResult === "string"
        ? probeResult
        : state.kind === "loaded" && state.value === probeResult
          ? "checked"
          : "checking",
    probe: () => {
      requested.current = subject.visit;
      setProbeResult("checking");
      read?.refresh("user-request");
    },
    retry: () => read?.refresh("user-request"),
  };
}

interface InventoryOptions {
  readonly bridge: PlatformBridge;
  readonly clock: Clock;
  /** Keep sign-in events and binding changes live even between visits to the page. */
  readonly visible?: boolean;
  readonly operations?: ReturnType<typeof inventoryCallsOver>;
  readonly onSignIn?: (completion: McpServerSignInCompletedPayload) => void;
}

interface InventoryActions {
  readonly paused: boolean;
  readonly probeState: ProbeState;
  readonly probe: () => void;
  readonly retry: () => void;
}

type ProbeState = "idle" | "checking" | "checked" | "failed";
type ProbeResult = Exclude<ProbeState, "checked"> | McpInventory;
