// The key each binding answers while the terminal has focus. A program in the terminal reads every
// Ctrl combination, so on Windows and Linux an app chord held on Ctrl moves up to Ctrl+Shift where
// no other binding holds that key, and a chord already on Ctrl+Shift keeps its one meaning. On
// macOS no program can be sent a ⌘ chord, so a ⌘ chord answers as it is. Every other press goes to
// the program.

import type { KeybindingPress } from "tinykeys";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { splitChordTokens } from "#renderer/lib/chord/format.js";
import type { Keybinding } from "../commands/keybinding.js";
import { normalizePressForComparison } from "./chord.js";
import { prepareBindings, type PreparedBinding } from "./conflicts.js";

/** The usable keys and the unshifted bindings whose terminal key another command holds. */
export interface TerminalBindings {
  readonly presses: ReadonlyMap<PreparedBinding, KeybindingPress>;
  readonly blocked: readonly {
    readonly candidate: PreparedBinding;
    readonly holder: PreparedBinding;
  }[];
}

/** The terminal owns these keys even when it has no selection or input is locked. */
export function terminalClipboardPresses(convention: KeyboardConvention): {
  readonly copy: KeybindingPress;
  readonly paste: KeybindingPress;
} {
  const key = convention.applicationModifier;
  const held = key === "Control" ? [key, "Shift"] : [key];
  return { copy: [held, [], "c"], paste: [held, [], "v"] };
}

/**
 * A program in the terminal gets every plain Ctrl press. A shifted shortcut keeps its one
 * meaning, so only an unused shifted key can stand in for a plain one.
 */
export function deriveTerminalPresses(
  prepared: readonly PreparedBinding[],
  convention: KeyboardConvention,
): TerminalBindings {
  const held = new Map(prepared.map((row) => [normalizePressForComparison(row.press), row]));
  const { copy, paste } = terminalClipboardPresses(convention);
  const clipboard = new Set([copy, paste].map(normalizePressForComparison));
  const presses = new Map<PreparedBinding, KeybindingPress>();
  const blocked: { candidate: PreparedBinding; holder: PreparedBinding }[] = [];
  for (const candidate of prepared) {
    if (candidate.binding.answersInTerminal === false) continue;
    const [required, optional, key] = candidate.press;
    const modifier = convention.applicationModifier;
    if (!required.includes(modifier)) continue;
    const press: KeybindingPress =
      modifier === "Control" && !required.includes("Shift")
        ? [[...required, "Shift"], optional, key]
        : candidate.press;
    const normalized = normalizePressForComparison(press);
    if (clipboard.has(normalized)) continue;
    const holder = held.get(normalized);
    if (press !== candidate.press && holder) {
      blocked.push({ candidate, holder });
    } else {
      presses.set(candidate, press);
    }
  }
  return { presses, blocked };
}

/** One printable chord per command that answers while the terminal has focus. */
export function terminalChordLabels(
  bindings: readonly Keybinding[],
  convention: KeyboardConvention,
): ReadonlyMap<string, string> {
  const { prepared } = prepareBindings(bindings, convention);
  const { presses } = deriveTerminalPresses(prepared, convention);
  const labels = new Map<string, string>();
  for (const [entry, press] of presses) {
    const { chord, commandId } = entry.binding;
    if (labels.has(commandId)) continue;
    const { key } = splitChordTokens(chord);
    const [required, optional] = press;
    labels.set(commandId, [...required, ...optional.map((name) => `[${name}]`), key].join("+"));
  }
  return labels;
}
