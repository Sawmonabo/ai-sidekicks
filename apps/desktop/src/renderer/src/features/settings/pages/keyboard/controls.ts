import { formatCount } from "#renderer/lib/wire/figures.js";
import type { SettingsControl } from "../../types.js";

/** The head of the Keyboard page's chord list. */
export const CHORDS_HEADING = "Chords";

/** The controls the Keyboard page draws that search finds, in the order the page draws them. */
export const KEYBOARD_CONTROLS: Readonly<Record<"shortcutSearch", SettingsControl>> = {
  shortcutSearch: { id: "shortcut-search", label: "Search shortcuts", heading: CHORDS_HEADING },
};

/** No reset is offered until a shortcut differs from the shipped bindings. */
export function resetShortcutsControl(count: number): SettingsControl | undefined {
  if (count === 0) return undefined;
  return {
    id: "reset-shortcuts",
    label: `Reset all ${formatCount(count)} changed ${count === 1 ? "shortcut" : "shortcuts"}`,
    heading: CHORDS_HEADING,
  };
}
