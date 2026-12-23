// One keystroke, parsed, matched and compared. The only tinykeys use is here: `parseKeybinding`
// turns `"$mod+k"` into modifier sets and a key, and `matchKeybindingPress` matches a
// `KeyboardEvent` against a parsed press. `tinykeys()` itself is not used (see
// `table.ts`). Printing and speaking chords lives in `lib/chord/format.ts`; the shared
// key fold keeps the printer and the conflict comparator agreeing that `k` and `KeyK` are one
// key.

import { matchKeybindingPress, parseKeybinding, type KeybindingPress } from "tinykeys";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { encodeChordKeyCode, foldChordKeyToken } from "#renderer/lib/chord/format.js";
import {
  PLATFORM_MODIFIER_CHORD_TOKEN,
  SPELLED_MODIFIER_TOKENS,
} from "#renderer/lib/chord/modifiers.js";

/** Why a chord string was refused. */
export type ChordParseErrorKind =
  | "empty-chord"
  | "sequence-unsupported"
  | "no-key"
  | "unknown-modifier";

/** A chord that parsed, or the reason it did not. */
export type ChordParseResult =
  | { readonly ok: true; readonly press: KeybindingPress }
  | { readonly ok: false; readonly kind: ChordParseErrorKind; readonly message: string };

/**
 * Parses a chord into the single press the table matches against. Multi-press sequences such
 * as `"g d"` are refused at install: supporting them needs a pending-press timer on the input path.
 * A modifier named other than as spelled (`Cmd`, `Ctrl`, `shift`) is refused too, since tinykeys
 * asks the event for it by that name and no event answers.
 */
export function parseChord(chord: string): ChordParseResult {
  const trimmed = chord.trim();
  if (trimmed.length === 0) {
    return { ok: false, kind: "empty-chord", message: "The chord is empty" };
  }
  const presses = parseKeybinding(trimmed);
  if (presses.length > 1) {
    return {
      ok: false,
      kind: "sequence-unsupported",
      message: `"${trimmed}" is a sequence of presses, and a shortcut is one chord`,
    };
  }
  const press = presses[0];
  if (press === undefined) {
    return { ok: false, kind: "empty-chord", message: "The chord is empty" };
  }
  const key = press[2];
  if (typeof key === "string" && key.length === 0) {
    return { ok: false, kind: "no-key", message: `"${trimmed}" names modifiers but no key` };
  }
  const unknownModifier = [...press[0], ...press[1]].find(
    (modifier) => !KEYBINDING_MODIFIER_NAMES.has(modifier),
  );
  if (unknownModifier !== undefined) {
    return {
      ok: false,
      kind: "unknown-modifier",
      message: `"${trimmed}" names ${unknownModifier}, which is not a modifier key`,
    };
  }
  if (typeof key !== "string") return { ok: true, press };
  const letter = /^(?:Key)?([a-z])$/i.exec(key)?.[1];
  const token = letter ?? encodeChordKeyCode(key);
  return { ok: true, press: [press[0], press[1], token] };
}

/** AltGr produces text even on systems reporting the press as Ctrl+Alt. */
export function isAltGraphPress(
  event: Pick<KeyboardEvent, "ctrlKey" | "altKey" | "shiftKey"> &
    Partial<Pick<KeyboardEvent, "key" | "code" | "getModifierState">>,
  convention: KeyboardConvention,
): boolean {
  if (convention.applicationModifier !== "Control") return false;
  if (event.getModifierState?.("AltGraph")) return true;
  return (
    event.ctrlKey &&
    event.altKey &&
    event.key !== undefined &&
    convention.controlAltTypes?.(event.key, event.code ?? "", event.shiftKey) === true
  );
}

/** Follow the typed letter across layouts, falling back to its US position on non-Latin keys. */
export function chordMatchesEvent(
  press: KeybindingPress,
  event: KeyboardEvent,
  convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
): boolean {
  const [required, optional, key] = press;
  const option = convention.applicationModifier === "Meta" && required.includes("Alt");
  if (typeof key === "string" && key.length === 1 && (option || !/^[a-z]$/i.test(event.key))) {
    press = [required, optional, encodeChordKeyCode(key)];
  }
  return matchKeybindingPress(event, press) && !isAltGraphPress(event, convention);
}

/**
 * A comparison key for a parsed press (required modifiers, optional modifiers, key), normalized
 * so two spellings of one keystroke collide. A regular-expression key is compared by its source.
 */
export function normalizePressForComparison(press: KeybindingPress): string {
  const [requiredModifiers, optionalModifiers, key] = press;
  const required = [...requiredModifiers].sort().join("+");
  const optional = [...optionalModifiers].sort().join("+");
  const keyText = typeof key === "string" ? foldChordKeyToken(key) : `re:${key.source}`;
  return `${required}|${optional}|${keyText}`;
}

/** The modifier names a parsed press may hold: the spelled ones, with `$mod` already resolved. */
const KEYBINDING_MODIFIER_NAMES: ReadonlySet<string> = new Set(
  SPELLED_MODIFIER_TOKENS.filter((token) => token !== PLATFORM_MODIFIER_CHORD_TOKEN),
);
