import { useEffect } from "react";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { WindowStore } from "../store.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";

/** Destination shortcuts run after any inline question or held control has had its turn. */
export function useDestinationKeys(
  frameStore: WindowStore,
  handle: (event: KeyboardEvent) => void,
): void {
  const owner = useOwnerWindow();
  const latest = useLatestRef(handle);
  useEffect(() => {
    const listen = (event: KeyboardEvent): void => {
      if (
        !event.isComposing &&
        !event.defaultPrevented &&
        !event.altKey &&
        !frameStore.getState().isModalDialogOpen
      ) {
        latest.current(event);
      }
    };
    owner.document.addEventListener("keydown", listen);
    return () => owner.document.removeEventListener("keydown", listen);
  }, [frameStore, latest, owner]);
}
