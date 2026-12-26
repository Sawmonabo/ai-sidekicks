import { useCallback, useSyncExternalStore } from "react";

import { useKeyBoundValue } from "#renderer/hooks/useKeyBoundValue.js";
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import { DurableViewState } from "#renderer/store/persistence/durable-view-state.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";

/** The preferred width in CSS pixels, independent of a window's current limits. */
export interface SessionsTrackWidth {
  readonly widthPx: number | undefined;
  readonly setWidth: (widthPx: number | undefined) => void;
}

type KeptWidth = { readonly list?: { readonly widthPx: number } };

// One preference for both lists and all windows. An absent width follows the text size.
const widths = new KeyBoundHolder(
  (store: UiStateStore) =>
    new DurableViewState<KeptWidth>({
      store,
      key: "sessions-track",
      valueClass: "layout",
      initial: {},
      narrow(raw) {
        const list = isWireRecord(raw) ? raw["list"] : undefined;
        const widthPx = isWireRecord(list) ? list["widthPx"] : undefined;
        return typeof widthPx === "number" && Number.isFinite(widthPx) && widthPx > 0
          ? { list: { widthPx } }
          : undefined;
      },
    }),
);

/** Restore the device preference once. A reset during the read supersedes it just like a drag. */
export function useSessionsTrackWidth(store: UiStateStore): SessionsTrackWidth {
  const { value, subscribe, acquire } = useKeyBoundValue(widths, store, hydrate);
  const widthPx = useSyncExternalStore(subscribe, () => value?.value.list?.widthPx);
  const setWidth = useCallback(
    (next: number | undefined) => {
      void acquire().commit(next === undefined ? {} : { list: { widthPx: next } });
    },
    [acquire],
  );
  return { widthPx, setWidth };
}

function hydrate(width: DurableViewState<KeptWidth>): void {
  void width.hydrate();
}
