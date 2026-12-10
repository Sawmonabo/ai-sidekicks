import { useEffect, useState } from "react";

import type { WindowStore } from "#renderer/store/window/store.js";
import type { OpenWindowStore } from "../window/stores.js";

/**
 * Raises the safe start's toast in every open window while the app came back after repeated
 * problems without the windows it had: `Restore windows` reopens them from the kept layout. A
 * restore that failed leaves it offered, so it can be pressed again; once the restore is no longer
 * offered, the toast is taken from every window. A window whose toast was closed is not raised in
 * again.
 */
export function useSafeStartToast(
  windows: readonly OpenWindowStore[],
  isRestoreOffered: boolean,
  restoreWindows: () => void,
): void {
  // The toast each window was raised in, by its store; a store is raised in once.
  const [raisedToastIds] = useState(() => new Map<WindowStore, number | undefined>());
  useEffect(() => {
    // A closed window's store is dropped, so the map holds only the windows open now.
    const openStores = new Set(windows.map(({ store }) => store));
    for (const store of raisedToastIds.keys()) {
      if (!openStores.has(store)) {
        raisedToastIds.delete(store);
      }
    }
    if (!isRestoreOffered) {
      for (const [store, toastId] of raisedToastIds) {
        if (toastId !== undefined) {
          store.takeToast(toastId);
        }
        raisedToastIds.set(store, undefined);
      }
      return;
    }
    for (const { store } of windows) {
      if (raisedToastIds.has(store)) {
        continue;
      }
      raisedToastIds.set(
        store,
        store.showToast({
          title: "Couldn't reopen windows",
          detail: "Restarted after repeated problems",
          ink: "settled",
          leaving: { kind: "close" },
          act: { label: "Restore windows", onAct: restoreWindows },
        }),
      );
    }
  }, [windows, isRestoreOffered, restoreWindows, raisedToastIds]);
}
