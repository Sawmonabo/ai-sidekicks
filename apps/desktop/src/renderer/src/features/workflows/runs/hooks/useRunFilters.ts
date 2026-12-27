import { useCallback, useEffect, useMemo, useRef, useSyncExternalStore } from "react";

import type { WorkflowVersionsHandoff } from "../../handoffs.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { DurableViewState } from "#renderer/store/persistence/durable-view-state.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import {
  DEFAULT_RUN_FILTERS,
  RUN_FILTERS_KEY,
  narrowRunFilters,
  persistedRunFilters,
  type RunFilters,
} from "../filters.js";

/** The runs table's filters, the act that changes them, and the last refused write. */
export interface RunFiltersHold {
  readonly filters: RunFilters;
  readonly setFilters: (next: RunFilters) => void;
  readonly lastRefusal: Refusal | undefined;
}

/**
 * The runs table's four filters, kept on this device: read once when the screen opens, written
 * on every change, and drawn from memory first so a store that is empty or refuses still leaves
 * the table working.
 */
export function useRunFilters(
  uiStateStore: UiStateStore,
  versionFilter: WorkflowVersionsHandoff | undefined,
  onClearVersionFilter: () => void,
  definitionId?: string,
): RunFiltersHold {
  const state = useMemo(
    () =>
      new DurableViewState<Record<string, string>>({
        store: uiStateStore,
        key: RUN_FILTERS_KEY,
        valueClass: "selection",
        initial: persistedRunFilters(DEFAULT_RUN_FILTERS),
        narrow: (raw) => {
          const narrowed = narrowRunFilters(raw);
          return narrowed === undefined ? undefined : persistedRunFilters(narrowed);
        },
      }),
    [uiStateStore],
  );
  const hydration = useRef<Promise<void> | undefined>(undefined);
  useEffect(() => {
    hydration.current = state.hydrate();
    return () => {
      state.dispose();
    };
  }, [state]);
  // A command picks a workflow just as the select does, retaining the other three filters.
  useEffect(() => {
    if (definitionId === undefined) return;
    let isCurrent = true;
    void hydration.current?.then(() => {
      if (!isCurrent) return;
      const saved = narrowRunFilters(state.value) ?? DEFAULT_RUN_FILTERS;
      if (saved.definitionId !== definitionId) {
        void state.commit(persistedRunFilters({ ...saved, definitionId }));
      }
      onClearVersionFilter();
    });
    return () => {
      isCurrent = false;
    };
  }, [state, definitionId, onClearVersionFilter]);
  const subscribe = useCallback(
    (onStoreChange: () => void) => state.subscribe(onStoreChange),
    [state],
  );
  const readValue = useCallback(() => state.value, [state]);
  const stored = useSyncExternalStore(subscribe, readValue, readValue);
  const readRefusal = useCallback(() => state.lastRefusal, [state]);
  const lastRefusal = useSyncExternalStore(subscribe, readRefusal, readRefusal);
  const filters = useMemo(() => {
    const saved = narrowRunFilters(stored) ?? DEFAULT_RUN_FILTERS;
    if (definitionId !== undefined) return { ...saved, definitionId };
    return versionFilter === undefined
      ? saved
      : { ...saved, definitionId: versionFilter.definitionId, versionFilter };
  }, [stored, versionFilter, definitionId]);
  const setFilters = useCallback(
    (next: RunFilters) => {
      if (
        definitionId !== undefined ||
        (versionFilter !== undefined && next.versionFilter === undefined)
      ) {
        onClearVersionFilter();
      }
      void state.commit(persistedRunFilters(next));
    },
    [state, onClearVersionFilter, versionFilter, definitionId],
  );
  return { filters, setFilters, lastRefusal };
}
