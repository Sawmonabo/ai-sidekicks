// One keystroke, parsed, matched and compared. After expanding the application modifier,
// `parseKeybinding` reads modifier sets and a key, and `matchKeybindingPress` matches a
// `KeyboardEvent` against a parsed press. `tinykeys()` itself is not used (see
// `table.ts`). Printing and speaking chords lives in `lib/chord/format.ts`; the shared
// key fold keeps the printer and the conflict comparator agreeing that `k` and `KeyK` are one
// key.

import { matchKeybindingPress, parseKeybinding, type KeybindingPress } from "tinykeys";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { resolvePlatformModifier } from "#renderer/lib/chord/format.js";
import {
  encodeChordKeyCode,
  foldChordKeyToken,
  isModifierKey,
  pressForEvent,
  PRESS_MODIFIERS,
} from "#shared/chord.js";

/** Why a chord string was refused. */
export type ChordParseErrorKind =
  | "empty-chord"
  | "sequence-unsupported"
  | "invalid-key"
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
export function parseChord(
  chord: string,
  convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
): ChordParseResult {
  const trimmed = chord.trim();
  if (trimmed.length === 0) {
    return { ok: false, kind: "empty-chord", message: "The chord is empty" };
  }
  if (trimmed.includes(" ")) {
    return {
      ok: false,
      kind: "sequence-unsupported",
      message: `"${trimmed}" is a sequence of presses, and a shortcut is one chord`,
    };
  }
  let press: KeybindingPress | undefined;
  try {
    press = parseKeybinding(resolvePlatformModifier(trimmed, convention))[0];
  } catch (error) {
    // A malformed key pattern in the stored map must not prevent loading the other shortcuts.
    if (!(error instanceof SyntaxError)) throw error;
    return { ok: false, kind: "invalid-key", message: `"${trimmed}" has an invalid key pattern` };
  }
  if (press === undefined) {
    return { ok: false, kind: "empty-chord", message: "The chord is empty" };
  }
  const key = press[2];
  if (typeof key === "string" && (key.length === 0 || isModifierKey(key))) {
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

/** Follow the typed letter across layouts, falling back to its US position on non-Latin keys. */
export function chordMatchesEvent(
  press: KeybindingPress,
  event: KeyboardEvent,
  convention: KeyboardConvention = HOST_KEYBOARD_CONVENTION,
): boolean {
  const candidate = pressForEvent(press, event, convention);
  return candidate !== undefined && matchKeybindingPress(event, candidate);
}

/** Match a control's fixed application shortcut after the window's bindings have had a turn. */
export function matchesApplicationKey(event: KeyboardEvent, key: string): boolean {
  if (event.defaultPrevented) return false;
  const modifier = HOST_KEYBOARD_CONVENTION.applicationModifier;
  return chordMatchesEvent([[modifier], [], key], event);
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
const KEYBINDING_MODIFIER_NAMES: ReadonlySet<string> = new Set(PRESS_MODIFIERS);
