import { useLayoutEffect, useRef } from "react";
import { isPlainEscape } from "#renderer/lib/editable-target.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** One picker across the button, keyboard shortcut and palette command in this window. */
export function useNewSessionPick(frameStore: WindowStore): {
  readonly isOpen: boolean;
  readonly openButtonRef: React.RefObject<HTMLButtonElement | null>;
  readonly firstRowRef: React.RefObject<HTMLButtonElement | null>;
  readonly toggle: () => void;
} {
  const isOpen = useWindowStore(frameStore, (state) => state.newSessionPicker !== undefined);
  const openButtonRef = useRef<HTMLButtonElement>(null);
  const firstRowRef = useRef<HTMLButtonElement>(null);

  useLayoutEffect(() => {
    const button = openButtonRef.current;
    const container = button?.parentElement;
    if (!isOpen || button === null || container == null) {
      return;
    }
    firstRowRef.current?.focus();
    const ownerDocument = button.ownerDocument;
    const dismiss = (event: PointerEvent): void => {
      if (!event.composedPath().includes(container)) {
        frameStore.dismissNewSessionPicker();
      }
    };
    function escape(event: KeyboardEvent): void {
      if (!event.defaultPrevented && isPlainEscape(event)) {
        event.preventDefault();
        if (!event.repeat) frameStore.toggleNewSessionPicker();
      }
    }
    ownerDocument.addEventListener("pointerdown", dismiss, true);
    ownerDocument.addEventListener("keydown", escape);
    return () => {
      ownerDocument.removeEventListener("pointerdown", dismiss, true);
      ownerDocument.removeEventListener("keydown", escape);
      if (container.contains(ownerDocument.activeElement)) {
        button.focus({ preventScroll: true });
      }
    };
  }, [frameStore, isOpen]);

  return {
    isOpen,
    openButtonRef,
    firstRowRef,
    toggle: () => {
      frameStore.toggleNewSessionPicker();
    },
  };
}
