import { useEffect } from "react";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { isScreenBehindList, type WindowStore } from "../store.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";

/** Destination shortcuts run after any inline question or held control has had its turn. */
export function useDestinationKeys(
  frameStore: WindowStore,
  handle: (event: KeyboardEvent) => void,
): void {
  const owner = useOwnerWindow();
  const latest = useLatestRef(handle);
  useEffect(() => {
    const screen = owner.document.querySelector("main");
    const listen = (event: KeyboardEvent): void => {
      const state = frameStore.getState();
      if (
        !event.isComposing &&
        !event.defaultPrevented &&
        !event.altKey &&
        !state.isModalDialogOpen &&
        !isScreenBehindList(state) &&
        isVisibleKeyTarget(screen)
      ) {
        latest.current(event);
      }
    };
    owner.document.addEventListener("keydown", listen);
    return () => owner.document.removeEventListener("keydown", listen);
  }, [frameStore, latest, owner]);
}
