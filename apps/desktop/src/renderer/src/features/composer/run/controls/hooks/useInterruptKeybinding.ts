import { useEffect } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { isTerminalTarget } from "#renderer/lib/editable-target.js";
import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { useCanInterrupt } from "#renderer/registries/keybindings/hooks/useSessionDismissals.js";
import { INTERRUPT_BINDING_ID } from "#renderer/registries/keybindings/local.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import {
  DRAFT_LINE_CLASS_NAME,
  draftLineIn,
} from "#renderer/features/composer/draft-line/caret.js";

/** Let dialogs, widgets and the focused child take the press before the lead can interrupt. */
export function useInterruptKeybinding(
  subject: "child" | "lead",
  session: SessionStore,
  interrupt: (() => void) | undefined,
): void {
  const owner = useOwnerWindow();
  const { isCommandTarget } = useSessionViews();
  const matches = useLocalKeybinding(INTERRUPT_BINDING_ID);
  const canInterrupt = useCanInterrupt();
  const act = useLatestRef(interrupt);
  const active = interrupt !== undefined;
  useEffect(() => {
    if (!active || !isCommandTarget) return;
    const handle = (event: KeyboardEvent): void => {
      if (
        event.repeat ||
        !matches(event) ||
        isTerminalTarget(event.target) ||
        session.composerRequests.editSnapshot() !== undefined ||
        !canInterrupt(event, owner.document)
      )
        return;
      // Child controls are already scoped to focus anywhere in their own view. The lead
      // takes the shortcut only from the live message box, after its own handlers ran.
      if (subject === "lead") {
        const focused = owner.document.activeElement;
        const field = focused?.closest<HTMLElement>(`.${DRAFT_LINE_CLASS_NAME}`);
        if (!field || focused !== event.target || draftLineIn(field) !== focused) return;
        if (field.closest(".meridian-composer")?.querySelector(".meridian-command-discovery"))
          return;
      }
      event.preventDefault();
      act.current?.();
    };
    if (subject === "child") {
      owner.document.addEventListener("keydown", handle);
      return () => owner.document.removeEventListener("keydown", handle);
    }
    owner.addEventListener("keydown", handle);
    return () => owner.removeEventListener("keydown", handle);
  }, [subject, session, owner, active, isCommandTarget, act, matches, canInterrupt]);
}
