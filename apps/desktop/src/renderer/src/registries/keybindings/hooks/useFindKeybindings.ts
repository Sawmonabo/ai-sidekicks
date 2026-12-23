import { useMemo, type KeyboardEventHandler } from "react";
import type { FindStepDirection } from "#renderer/lib/find.js";
import { chordMatchesEvent } from "../chord.js";
import { prepareBindings } from "../conflicts.js";
import { keybindingOverrides } from "../overrides/store.js";
import { useKeybindingSnapshot } from "./useKeybindingSnapshot.js";

/** A focused Find field evaluates these keys locally, independently of window-wide shortcuts. */
export const WHEN_FIND_FOCUSED = "findFocused";

/** The focused find box owns its plain keys, so Enter elsewhere still sends a message. */
export function useFindKeybindings(
  step: (direction: FindStepDirection) => void,
  close: () => void,
): KeyboardEventHandler<HTMLInputElement> {
  const { bindings, recording } = useKeybindingSnapshot(keybindingOverrides);
  const presses = useMemo(
    () => prepareBindings(bindings.filter((key) => key.when === WHEN_FIND_FOCUSED)).prepared,
    [bindings],
  );
  return (event) => {
    if (recording || event.nativeEvent.isComposing) return;
    const key = presses.find(({ press }) => chordMatchesEvent(press, event.nativeEvent));
    if (key === undefined) return;
    event.preventDefault();
    event.stopPropagation();
    switch (key.binding.commandId) {
      case "transcript.findNextInBox":
        step("next");
        break;
      case "transcript.findPrevious":
        step("previous");
        break;
      case "transcript.closeFind":
        close();
        break;
    }
  };
}
