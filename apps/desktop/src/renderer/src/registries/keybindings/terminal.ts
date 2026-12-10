// The key each binding answers while the terminal has focus. A program in the terminal reads every
// Ctrl combination, so on Windows and Linux an app chord held on Ctrl moves up to Ctrl+Shift where
// no other binding holds that key, and a chord already on Ctrl+Shift keeps its one meaning. On
// macOS no program can be sent a ⌘ chord, so a ⌘ chord answers as it is. Every other press goes to
// the program.

import type { KeybindingPress } from "tinykeys";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { encodeChordKeyCode } from "#renderer/lib/chord/format.js";
import { normalizePressForComparison } from "./chord.js";
import type { PreparedBinding } from "./conflicts.js";

/**
 * The press each binding answers while the terminal has focus. A binding left out has no key
 * there: its act cannot act from the terminal, its chord holds no application modifier, or the key
 * it would move to belongs to another binding.
 */
export function deriveTerminalPresses(
  prepared: readonly PreparedBinding[],
  convention: KeyboardConvention,
): ReadonlyMap<PreparedBinding, KeybindingPress> {
  const heldPresses = new Set(
    prepared.map((candidate) => normalizePressForComparison(candidate.press)),
  );
  const terminalPresses = new Map<PreparedBinding, KeybindingPress>();
  for (const candidate of prepared) {
    const press = deriveTerminalPress(candidate, heldPresses, convention);
    if (press !== undefined) {
      terminalPresses.set(candidate, press);
    }
  }
  return terminalPresses;
}

function deriveTerminalPress(
  candidate: PreparedBinding,
  heldPresses: ReadonlySet<string>,
  convention: KeyboardConvention,
): KeybindingPress | undefined {
  if (candidate.binding.answersInTerminal === false) {
    return undefined;
  }
  const [requiredModifiers, optionalModifiers, key] = candidate.press;
  if (!requiredModifiers.includes(convention.applicationModifier)) {
    return undefined;
  }
  if (convention.applicationModifier === "Meta" || requiredModifiers.includes("Shift")) {
    return candidate.press;
  }
  // Matched on the physical key, since Shift changes the character a digit or punctuation types.
  const shifted: KeybindingPress = [
    [...requiredModifiers, "Shift"],
    optionalModifiers,
    typeof key === "string" ? encodeChordKeyCode(key) : key,
  ];
  return heldPresses.has(normalizePressForComparison(shifted)) ? undefined : shifted;
}
