import { createContext, useEffect, useState } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { isAltGraphPress } from "#shared/chord.js";
import { isTerminalTarget } from "#renderer/lib/editable-target.js";
import { terminalChordLabels } from "#renderer/registries/keybindings/terminal.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { SESSION_POSITIONS } from "../contributions/navigation.js";
import { visibleSessionRows } from "./useSessionNavigation.js";

/** The numbered shortcuts shown while the application modifier is down. */
export const SessionPositions: React.Context<ReadonlyMap<string, string> | undefined> =
  createContext<ReadonlyMap<string, string> | undefined>(undefined);

/** Stamp only visible rows, using the live binding so a cleared shortcut leaves its age intact. */
export function useSessionPositions(open: boolean): ReadonlyMap<string, string> | undefined {
  const owner = useOwnerWindow();
  const { recording, bindings } = useKeybindingSnapshot(keybindingOverrides);
  const [positions, setPositions] = useState<ReadonlyMap<string, string>>();
  useEffect(() => {
    if (!open || recording) return;
    const terminal = terminalChordLabels(bindings, HOST_KEYBOARD_CONVENTION);
    const clear = () => setPositions(undefined);
    const read = (event: KeyboardEvent) => {
      if (
        event.isComposing ||
        !event.getModifierState(HOST_KEYBOARD_CONVENTION.applicationModifier) ||
        isAltGraphPress(event, HOST_KEYBOARD_CONVENTION) ||
        owner.document.querySelector('[role="dialog"],[role="menu"],[role="alertdialog"]')
      ) {
        clear();
        return;
      }
      const rows = visibleSessionRows(owner.document);
      const inTerminal = isTerminalTarget(owner.document.activeElement);
      const marks = new Map<string, string>();
      SESSION_POSITIONS.forEach(({ id }, index) => {
        const sessionId = rows[index]?.dataset["sessionId"];
        const chord = inTerminal
          ? terminal.get(id)
          : bindings.find((binding) => binding.commandId === id)?.chord;
        if (chord && sessionId) marks.set(sessionId, chord);
      });
      setPositions(marks);
    };
    owner.addEventListener("keydown", read);
    owner.addEventListener("keyup", read, true);
    owner.addEventListener("blur", clear);
    return () => {
      owner.removeEventListener("keydown", read);
      owner.removeEventListener("keyup", read, true);
      owner.removeEventListener("blur", clear);
      clear();
    };
  }, [owner, recording, open, bindings]);
  return positions;
}
