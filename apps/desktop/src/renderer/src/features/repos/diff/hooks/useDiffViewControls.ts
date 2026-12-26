import { useSyncExternalStore } from "react";
import { useKeyBoundValue } from "#renderer/hooks/useKeyBoundValue.js";
import { preferencesHolder, DEFAULTS, type Preferences } from "../history.js";
import type { DurableViewState } from "#renderer/store/persistence/durable-view-state.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { DiffViewMode } from "../model.js";

/** What the view control holds, and the setter that moves it. */
export interface DiffViewControls {
  readonly viewMode: DiffViewMode;
  readonly hideFiles: boolean;
  setHideFiles(hideFiles: boolean): void;
  toggleViewMode(): void;
}

/** Share the two explicit reading preferences. A narrow pane's automatic fold stays local. */
export function useDiffViewControls(store: UiStateStore): DiffViewControls {
  const { value, acquire, subscribe } = useKeyBoundValue(preferencesHolder, store, open);
  const preferences = useSyncExternalStore(subscribe, () => value?.value ?? DEFAULTS);
  return {
    viewMode: preferences.split ? "split" : "unified",
    hideFiles: preferences.hideFiles,
    setHideFiles: (hideFiles) => {
      const owner = acquire();
      void owner.hydrate().then(() => {
        if (preferencesHolder.valueIfCurrent(store) === owner)
          void owner.commit({ ...owner.value, hideFiles });
      });
    },
    toggleViewMode: () => {
      const owner = acquire();
      void owner.hydrate().then(() => {
        if (preferencesHolder.valueIfCurrent(store) === owner)
          void owner.commit({ ...owner.value, split: !preferences.split });
      });
    },
  };
}

function open(value: DurableViewState<Preferences>): void {
  void value.hydrate();
}
