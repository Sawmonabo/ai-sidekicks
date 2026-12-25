// The same matching rules run before a native page gives up a key and when the console receives
// it. The renderer parses authored chords. The native page receives only literal key presses.

import type { SupportedPlatform } from "@ai-sidekicks/contracts/platform";

/** The longest command id or chord the keyboard map admits. */
export const KEYBOARD_MAP_TEXT_MAX_LEN = 256;

/** The Window menu's Close key, also reserved when the shell has focus. */
export const PC_WINDOW_CLOSE_CHORD = "Alt+F4";

/** File > Close uses the application modifier and this letter to close the focused view. */
export const CLOSE_VIEW_KEY = "w";

/** The application keys an input convention can use. */
const APPLICATION_MODIFIERS = ["Meta", "Control"] as const;

/** The names tinykeys can ask a keyboard about, after application modifier expansion. */
export const PRESS_MODIFIERS: readonly [
  ...typeof APPLICATION_MODIFIERS,
  "Alt",
  "AltGraph",
  "Shift",
] = [...APPLICATION_MODIFIERS, "Alt", "AltGraph", "Shift"];

/** The part of the selected keyboard needed to match an input event. */
export interface KeyboardInputRules {
  readonly applicationModifier: (typeof APPLICATION_MODIFIERS)[number];
  /** Whether Ctrl+Alt can type an AltGr character without the AltGr flag. */
  readonly controlAltCanType?: boolean;
  /** A separate system shortcut for closing the window and all its views. */
  readonly windowCloseChord?: string;
}

const PC_INPUT_RULES: KeyboardInputRules = {
  applicationModifier: "Control",
  windowCloseChord: PC_WINDOW_CLOSE_CHORD,
};

/** Main and the renderer use the same input rules for the host that owns the keyboard. */
export const KEYBOARD_INPUT_RULES: Readonly<Record<SupportedPlatform, KeyboardInputRules>> = {
  darwin: { applicationModifier: "Meta" },
  linux: PC_INPUT_RULES,
  win32: { ...PC_INPUT_RULES, controlAltCanType: true },
};

/** A held key cannot complete a shortcut, even in a saved map using a side-specific code. */
export function isModifierKey(key: string): boolean {
  return MODIFIER_KEYS.has(key.replace(/(?:Left|Right)$/i, "").toLowerCase());
}

/** Function keys can toggle the inspector without taking a printable key from the page. */
export function isFunctionKey(key: string): boolean {
  return /^F(?:[1-9]|1[0-9]|2[0-4])$/.test(key);
}

interface HeldKeys {
  readonly ctrlKey: boolean;
  readonly altKey: boolean;
  readonly metaKey: boolean;
  readonly shiftKey: boolean;
  readonly code: string;
}

/** Shift alone can type a capital letter and does not make a page shortcut claimable. */
export function carriesApplicationModifier(press: HeldKeys): boolean {
  return press.ctrlKey || press.metaKey || press.altKey;
}

/** A held shortcut ends on the first modifier release, or key release for a bare chord. */
export function releasesChord(press: HeldKeys, up: HeldKeys): boolean {
  if (!carriesApplicationModifier(press) && !press.shiftKey) return press.code === up.code;
  return (
    (press.ctrlKey && !up.ctrlKey) ||
    (press.metaKey && !up.metaKey) ||
    (press.altKey && !up.altKey) ||
    (press.shiftKey && !up.shiftKey)
  );
}

/** One parsed press. The native mirror only accepts the literal form. */
export type ChordPress<Key = string> = readonly [
  required: readonly string[],
  optional: readonly string[],
  key: Key,
];

/** Code names with a single printable symbol. The console also speaks these key names. */
export const PUNCTUATION_CODES: Readonly<Record<string, { glyph: string; spoken: string }>> = {
  Comma: { glyph: ",", spoken: "Comma" },
  Period: { glyph: ".", spoken: "Period" },
  Slash: { glyph: "/", spoken: "Slash" },
  Backslash: { glyph: "\\", spoken: "Backslash" },
  Semicolon: { glyph: ";", spoken: "Semicolon" },
  Quote: { glyph: "'", spoken: "Apostrophe" },
  Backquote: { glyph: "`", spoken: "Backtick" },
  BracketLeft: { glyph: "[", spoken: "Left bracket" },
  BracketRight: { glyph: "]", spoken: "Right bracket" },
  Minus: { glyph: "-", spoken: "Minus" },
  Equal: { glyph: "=", spoken: "Equals" },
};

/** The letter or digit a code stands for. Keep names such as `Keyboard` intact. */
export function decodeChordKeyToken(key: string): string {
  if (key.startsWith("Key") && key.length === 4) return key.slice(3);
  return key.startsWith("Digit") && key.length === 6 ? key.slice(5) : key;
}

/** Fold a key so `k`, `K` and `KeyK` identify one keystroke. */
export function foldChordKeyToken(key: string): string {
  return (PUNCTUATION_CODES[key]?.glyph ?? decodeChordKeyToken(key)).toUpperCase();
}

/** The physical key for a letter, digit or punctuation mark. Leave other names as written. */
export function encodeChordKeyCode(key: string): string {
  if (/^[a-z]$/i.test(key)) return `Key${key.toUpperCase()}`;
  if (/^[0-9]$/.test(key)) return `Digit${key}`;
  const punctuation = Object.entries(PUNCTUATION_CODES).find(([, value]) => value.glyph === key);
  return punctuation?.[0] ?? key;
}

/** AltGr produces text even on systems reporting the press as Ctrl+Alt. */
export function isAltGraphPress(event: ModifierInput, rules: KeyboardInputRules): boolean {
  if (rules.applicationModifier !== "Control") return false;
  if (event.getModifierState?.("AltGraph")) return true;
  const { key, code } = event;
  if (!rules.controlAltCanType || !event.ctrlKey || !event.altKey || key === undefined) {
    return false;
  }
  if (key === "Dead") return true;
  if ([...key].length !== 1 || /^[a-z]$/i.test(key)) return false;
  // Ctrl+Alt on a US keyboard still reports the key's ordinary character, including Shift.
  const base = foldChordKeyToken(code ?? "");
  if (key.toUpperCase() === base || (code === "Space" && key === " ")) return false;
  const position = "1234567890-=[]\\;',./`".indexOf(base);
  return !(event.shiftKey && position >= 0 && '!@#$%^&*()_+{}|:"<>?~'[position] === key);
}

/** Use the typed letter on Latin layouts and the physical key for other layouts and Option. */
export function followsKeyPosition(typed: string, option = false): boolean {
  return option || !/^[a-z]$/i.test(typed);
}

/** A press that belongs to text input has no shortcut to match. */
export function pressForEvent(
  press: ChordPress<string | RegExp>,
  event: ModifierInput & { readonly key: string; readonly isComposing: boolean },
  rules: KeyboardInputRules,
): ChordPress<string | RegExp> | undefined {
  if (event.isComposing || isAltGraphPress(event, rules)) return undefined;
  const [required, optional, key] = press;
  const option = rules.applicationModifier === "Meta" && required.includes("Alt");
  if (typeof key === "string" && key.length === 1 && followsKeyPosition(event.key, option)) {
    press = [required, optional, encodeChordKeyCode(key)];
  }
  // On a Command keyboard AltGraph means Option. tinykeys can infer an extra Control from
  // the browser platform, so check a real Control press before allowing that alias.
  if (
    rules.applicationModifier === "Meta" &&
    !event.ctrlKey &&
    event.getModifierState?.("AltGraph")
  ) {
    if (required.includes("Control")) return undefined;
    press = [required, [...optional, "Control"], press[2]];
  }
  return press;
}

interface ModifierInput {
  readonly ctrlKey: boolean;
  readonly altKey: boolean;
  readonly shiftKey: boolean;
  readonly key?: string;
  readonly code?: string;
  readonly getModifierState?: (key: "AltGraph") => boolean;
}

const MODIFIER_KEYS = new Set(
  [...PRESS_MODIFIERS, "CapsLock", "OS"].map((key) => key.toLowerCase()),
);
