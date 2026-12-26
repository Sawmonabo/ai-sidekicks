import { createContext, useEffect, useRef, useState, type Context, type ReactNode } from "react";
import type { McpServerSignInCompletedPayload } from "@ai-sidekicks/contracts/mcp/governance";
import { Emitter } from "#renderer/lib/emitter.js";
import { useToolInventory } from "#renderer/services/daemon/hooks/useToolInventory.js";
import type { inventoryCallsOver } from "#renderer/services/daemon/mcp/methods.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

type Inventory = ReturnType<typeof useToolInventory> & {
  readonly signIns: Emitter<McpServerSignInCompletedPayload>;
};

/** The live inventory belongs to the current Settings visit and its service connection. */
export const SettingsToolInventoryContext: Context<Inventory | undefined> = createContext<
  Inventory | undefined
>(undefined);

/** Open the subscription on the first MCP visit. Replacing the bridge discards unsaved forms. */
export function SettingsToolInventory(props: InventoryProps): ReactNode {
  const bridge = usePlatformBridge();
  // A page behind the list still needs a provider if the service comes
  // online or the bridge changes there. Only showing it again asks for a refresh.
  const needsInventory = props.visible || props.isRetained === true;
  const [visit, setVisit] = useState({ bridge, opened: needsInventory, key: 0 });
  if (visit.bridge !== bridge) {
    setVisit({ bridge, opened: needsInventory, key: visit.key + 1 });
  } else if (needsInventory && !visit.opened) {
    setVisit({ ...visit, opened: true });
  }
  return visit.opened ? <LiveInventory key={visit.key} {...props} /> : props.children;
}

interface InventoryProps {
  readonly children: ReactNode;
  readonly visible: boolean;
  readonly isRetained?: boolean;
  readonly operations?: ReturnType<typeof inventoryCallsOver>;
}

function LiveInventory({ children, operations, visible }: InventoryProps): ReactNode {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const [signIns] = useState(() => new Emitter<McpServerSignInCompletedPayload>("MCP sign-in"));
  const inventory = useToolInventory({
    bridge,
    clock,
    ...(operations && { operations }),
    onSignIn: (result) => signIns.emit(result),
  });
  const { read, state } = inventory;
  const wasVisible = useRef(visible);
  useEffect(() => {
    // An edit outside the app may not have produced a notification.
    if (visible && !wasVisible.current && state.kind !== "not-loaded") read.refresh("subscribe");
    wasVisible.current = visible;
  }, [visible, read, state.kind]);

  return (
    <SettingsToolInventoryContext.Provider value={{ ...inventory, signIns }}>
      {children}
    </SettingsToolInventoryContext.Provider>
  );
}
