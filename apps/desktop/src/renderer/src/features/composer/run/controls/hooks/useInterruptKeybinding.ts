import { useEffect } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { isTerminalTarget } from "#renderer/lib/editable-target.js";
import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";

/** Let dialogs, widgets and the focused child take the press before the lead can interrupt. */
export function useInterruptKeybinding(
  subject: "child" | "lead",
  interrupt: (() => void) | undefined,
): void {
  const owner = useOwnerWindow();
  const { isCommandTarget } = useSessionViews();
  const matches = useLocalKeybinding("composer.interrupt");
  const act = useLatestRef(interrupt);
  const active = interrupt !== undefined;
  useEffect(() => {
    if (!active || !isCommandTarget) return;
    const handle = (event: KeyboardEvent): void => {
      if (
        event.repeat ||
        !matches(event) ||
        isTerminalTarget(event.target) ||
        owner.document.querySelector('[role="dialog"],[role="alertdialog"],[role="menu"]')
      )
        return;
      event.preventDefault();
      act.current?.();
    };
    if (subject === "child") {
      owner.document.addEventListener("keydown", handle);
      return () => owner.document.removeEventListener("keydown", handle);
    }
    owner.addEventListener("keydown", handle);
    return () => owner.removeEventListener("keydown", handle);
  }, [subject, owner, active, isCommandTarget, act, matches]);
}
