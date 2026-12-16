import { useCallback, useContext, useMemo, useSyncExternalStore } from "react";
import { useSharedFeedsState } from "../../hooks/useSharedFeedsState.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import {
  agentDefinitions,
  DefinitionOrderContext,
  projectDefinitionRows,
  type AgentDefinitionFeed,
  type AgentDefinitions,
} from "../definitions.js";

/** One live registry, the order the person chose, and controls for the library. */
export interface AgentDefinitionReading {
  readonly state: AgentDefinitions;
  readonly readAgain: () => void;
  readonly byLastUsed: boolean;
  readonly toggleOrder: () => void;
  readonly orderRefusal: Refusal | undefined;
}

/** Read agents in the library's order, including when a chooser is the only reader. */
export function useAgentDefinitions(
  feed: AgentDefinitionFeed,
  canRead = true,
): AgentDefinitionReading {
  const inventory = useSharedFeedsState(agentDefinitions, feed, canRead);
  const order = useContext(DefinitionOrderContext);
  const watch = useCallback(
    (sink: () => void) => order?.subscribe(sink) ?? (() => undefined),
    [order],
  );
  const byLastUsed = useSyncExternalStore(watch, () => order?.value.lastUsed ?? false);
  const orderRefusal = useSyncExternalStore(watch, () => order?.lastRefusal);
  const state = useMemo(
    () =>
      inventory.status === "served"
        ? { ...inventory, definitions: projectDefinitionRows(inventory, byLastUsed) }
        : inventory,
    [inventory, byLastUsed],
  );
  return {
    state,
    byLastUsed,
    orderRefusal,
    readAgain: useCallback(() => agentDefinitions.reread(feed), [feed]),
    toggleOrder: useCallback(() => {
      if (order !== undefined) void order.commit({ lastUsed: !order.value.lastUsed });
    }, [order]),
  };
}
