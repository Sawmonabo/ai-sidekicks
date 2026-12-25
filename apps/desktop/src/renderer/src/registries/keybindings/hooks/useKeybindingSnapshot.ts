import { createContext, useCallback, useSyncExternalStore } from "react";

import type { KeybindingOverrideStore } from "../overrides/store.js";
import type { KeybindingSnapshot } from "../overrides/store.js";
import type { WindowWhenClauseContext } from "../../commands/when-clause/vocabulary.js";

/** A native page's window scope, absent while the console cannot take shortcuts. */
export const PreviewKeyContext: React.Context<WindowWhenClauseContext | undefined> = createContext<
  WindowWhenClauseContext | undefined
>(undefined);

/**
 * Reads the override store from a component and re-renders when an override is written. It uses
 * `useSyncExternalStore` because an effect misses an override written between render and subscribe.
 */
export function useKeybindingSnapshot(store: KeybindingOverrideStore): KeybindingSnapshot {
  const subscribe = useCallback(
    (onStoreChange: () => void) => store.subscribe(onStoreChange),
    [store],
  );
  const read = useCallback(() => store.snapshot, [store]);
  return useSyncExternalStore(subscribe, read, read);
}
