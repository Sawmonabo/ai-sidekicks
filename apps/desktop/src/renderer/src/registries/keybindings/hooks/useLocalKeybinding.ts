import { useMemo } from "react";
import { chordMatchesEvent, parseChord } from "../chord.js";
import type { LOCAL_KEYBINDINGS } from "../local.js";
import { keybindingOverrides } from "../overrides/store.js";
import { useKeybindingSnapshot } from "./useKeybindingSnapshot.js";

/** Match the focused control's current chord after it has yielded to any open menu or IME. */
export function useLocalKeybinding(
  commandId: (typeof LOCAL_KEYBINDINGS)[number]["commandId"],
): (event: KeyboardEvent) => boolean {
  const { bindings, recording } = useKeybindingSnapshot(keybindingOverrides);
  return useMemo(() => {
    const binding = bindings.find((entry) => entry.commandId === commandId);
    const parsed = binding && !recording ? parseChord(binding.chord) : undefined;
    return (event: KeyboardEvent) =>
      !event.defaultPrevented &&
      !event.isComposing &&
      parsed?.ok === true &&
      chordMatchesEvent(parsed.press, event);
  }, [bindings, commandId, recording]);
}
