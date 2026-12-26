import { createContext, useEffect, useMemo, useState } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { isAltGraphPress } from "#shared/chord.js";
import { hasKeyboardOverlay, isTerminalTarget } from "#renderer/lib/editable-target.js";
import { terminalChordLabels } from "#renderer/registries/keybindings/terminal.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { SESSION_POSITIONS } from "../contributions/navigation.js";
import type { SessionListOrder } from "../rows/session-list-order.js";

/** The numbered shortcuts shown while the application modifier is down. */
export const SessionPositions: React.Context<ReadonlyMap<string, string> | undefined> =
  createContext<ReadonlyMap<string, string> | undefined>(undefined);

/** Stamp only visible rows, using the live binding so a cleared shortcut leaves its age intact. */
export function useSessionPositions(
  open: boolean,
  rows: SessionListOrder["numbered"],
  pickerOpen: boolean,
): ReadonlyMap<string, string> | undefined {
  const owner = useOwnerWindow();
  const { recording, bindings } = useKeybindingSnapshot(keybindingOverrides);
  const [held, setHeld] = useState<"terminal" | "app">();
  useEffect(() => {
    if (!open || recording) return;
    const clear = () => setHeld(undefined);
    const read = (event: KeyboardEvent) => {
      if (
        event.isComposing ||
        !event.getModifierState(HOST_KEYBOARD_CONVENTION.applicationModifier) ||
        isAltGraphPress(event, HOST_KEYBOARD_CONVENTION) ||
        hasKeyboardOverlay(owner.document)
      ) {
        clear();
        return;
      }
      setHeld(isTerminalTarget(owner.document.activeElement) ? "terminal" : "app");
    };
    function focusChanged(): void {
      if (hasKeyboardOverlay(owner.document)) clear();
      else
        setHeld(
          (held) => held && (isTerminalTarget(owner.document.activeElement) ? "terminal" : "app"),
        );
    }
    owner.addEventListener("focusin", focusChanged);
    owner.addEventListener("keydown", read);
    owner.addEventListener("keyup", read, true);
    owner.addEventListener("blur", clear);
    return () => {
      owner.removeEventListener("focusin", focusChanged);
      owner.removeEventListener("keydown", read);
      owner.removeEventListener("keyup", read, true);
      owner.removeEventListener("blur", clear);
      clear();
    };
  }, [owner, recording, open]);
  return useMemo(() => {
    if (!open || pickerOpen || recording || !held) return undefined;
    const terminal =
      held === "terminal" ? terminalChordLabels(bindings, HOST_KEYBOARD_CONVENTION) : undefined;
    const marks = new Map<string, string>();
    SESSION_POSITIONS.forEach(({ id }, index) => {
      const sessionId = rows[index]?.sessionId;
      const chord = terminal
        ? terminal.get(id)
        : bindings.find((binding) => binding.commandId === id)?.chord;
      if (chord && sessionId) marks.set(sessionId, chord);
    });
    return marks;
  }, [bindings, held, open, pickerOpen, recording, rows]);
}
