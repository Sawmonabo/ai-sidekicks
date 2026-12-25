// How a keyboard chord is spelled, printed and spoken. It lives in `lib/` because `ChordHint` is a
// shared component below the registries; the conflict comparator, the reserved-chord lookup and
// the preview handback fold a key through `foldChordKeyToken`, so they and the printer agree that
// `k`, `K` and `KeyK` are one keystroke.
//
// Each key carries a glyph to show and words to speak, since a screen reader mispronounces glyphs
// such as ⌘. Every reader takes the keyboard as a parameter so a fixture can pin one.

import { decodeChordKeyToken, PUNCTUATION_CODES } from "#shared/chord.js";
import type { ChordKeyRendering, KeyboardConvention } from "./convention/contract.js";
import {
  CHORD_MODIFIER_TOKENS,
  PLATFORM_MODIFIER_CHORD_TOKEN,
  SPELLED_MODIFIER_TOKENS,
  type ChordModifierToken,
  type SpelledModifierToken,
} from "./modifiers.js";

/** One press of a chord: its held modifiers, in print order, and its key. */
export interface ChordPressRendering {
  readonly modifiers: readonly ChordKeyRendering[];
  readonly key: ChordKeyRendering;
}

/**
 * Split a chord into its modifier tokens and its key token, preserving `$mod`.
 *
 * Follows tinykeys' press grammar (`<mod>+<mod>+<key>`, `[mod]` optional; the lookbehind makes
 * `$mod++` split as the parser does).
 */
export function splitChordTokens(chord: string): { modifiers: readonly string[]; key: string } {
  const parts = chord.trim().split(/(?<=\w|\])\+/);
  const key = parts.pop() ?? "";
  return { modifiers: parts, key };
}

/**
 * Resolve required and optional modifiers before tinykeys can pick a key from the browser.
 * Leave the key itself, including a literal plus or a key pattern, untouched.
 */
export function resolvePlatformModifier(chord: string, convention: KeyboardConvention): string {
  if (!chord.includes(PLATFORM_MODIFIER_CHORD_TOKEN)) return chord;
  const { modifiers, key } = splitChordTokens(chord);
  const resolved = modifiers.map((token) =>
    token === `[${PLATFORM_MODIFIER_CHORD_TOKEN}]`
      ? `[${convention.applicationModifier}]`
      : resolveModifierToken(token, convention),
  );
  return [...resolved, key].join("+");
}

/**
 * A stored chord in the one spelling the app holds: each modifier named as tinykeys reads it
 * (`Ctrl` is `Control`, `Option` is `Alt`, case ignored), the platform's own modifier as `$mod`,
 * a modifier named twice kept once, the modifiers in spelling order and the key as written. An
 * unknown modifier name is kept as written, for the chord parser to refuse.
 */
export function normalizeChord(chord: string, convention: KeyboardConvention): string {
  return chord
    .trim()
    .split(" ")
    .filter((press) => press.length > 0)
    .map((press) => normalizePress(press, convention))
    .join(" ");
}

/**
 * A chord decomposed into the keys a person presses, printed and spoken; the source `ChordHint`
 * draws its keycaps from.
 *
 * A multi-press sequence renders as several entries, because this also renders chords that
 * `parseChord` never binds.
 */
export function renderChordForPlatform(
  chord: string,
  convention: KeyboardConvention,
): readonly ChordPressRendering[] {
  return chord
    .trim()
    .split(" ")
    .filter((press) => press.length > 0)
    .map((press) => renderSinglePress(press, convention));
}

/** The display form of a chord, each press as `convention` prints one (`⌘K`, `Ctrl+K`). */
export function formatChordForPlatform(chord: string, convention: KeyboardConvention): string {
  return renderChordForPlatform(chord, convention)
    .map((press) =>
      convention.printPress(
        press.modifiers.map((modifier) => modifier.glyph),
        press.key.glyph,
      ),
    )
    .join(" ");
}

function resolveModifierToken(token: string, convention: KeyboardConvention): string {
  return token === PLATFORM_MODIFIER_CHORD_TOKEN ? convention.applicationModifier : token;
}

function keyRendering(key: string, convention: KeyboardConvention): ChordKeyRendering {
  const decoded = decodeChordKeyToken(key);
  const punctuation = PUNCTUATION_CODES[decoded];
  if (punctuation !== undefined) {
    return punctuation;
  }
  const named = convention.namedKeys[decoded];
  if (named !== undefined) {
    return named;
  }
  // Upper-case a single character so `k` and `K`, one binding in tinykeys, print alike.
  const printed = decoded.length === 1 ? decoded.toUpperCase() : decoded;
  return { glyph: printed, spoken: printed };
}

function renderSinglePress(press: string, convention: KeyboardConvention): ChordPressRendering {
  const { modifiers, key } = splitChordTokens(press);
  const renderedModifiers: ChordKeyRendering[] = [];
  for (const token of modifiers) {
    // An optional modifier (`[Shift]`) is tolerated, not required, so it is not printed.
    if (token.startsWith("[") && token.endsWith("]")) {
      continue;
    }
    const modifier = convention.modifierKeys[resolveModifierToken(token, convention)];
    renderedModifiers.push(modifier ?? { glyph: token, spoken: token });
  }
  return { modifiers: renderedModifiers, key: keyRendering(key, convention) };
}

function normalizePress(press: string, convention: KeyboardConvention): string {
  const { modifiers, key } = splitChordTokens(press);
  const spelled = [...new Set(modifiers.map((token) => spellModifierToken(token, convention)))];
  return [...spelled.sort((left, right) => rankModifier(left) - rankModifier(right)), key].join(
    "+",
  );
}

// An optional modifier (`[Shift]`) keeps its brackets; an unknown name is kept as written.
function spellModifierToken(token: string, convention: KeyboardConvention): string {
  const isOptional = token.startsWith("[") && token.endsWith("]");
  const name = isOptional ? token.slice(1, -1) : token;
  const known = CHORD_MODIFIER_TOKENS.find(
    (candidate) => candidate.toLowerCase() === name.toLowerCase(),
  );
  const resolved = known === undefined ? name : (MODIFIER_TOKEN_ALIASES[known] ?? known);
  const spelled =
    resolved === convention.applicationModifier ? PLATFORM_MODIFIER_CHORD_TOKEN : resolved;
  return isOptional ? `[${spelled}]` : spelled;
}

/** The tokens tinykeys does not read, each with the modifier a stored chord means by it. */
const MODIFIER_TOKEN_ALIASES: Readonly<Record<string, SpelledModifierToken>> = {
  Ctrl: "Control",
  Option: "Alt",
} satisfies Readonly<
  Record<Exclude<ChordModifierToken, SpelledModifierToken>, SpelledModifierToken>
>;

// Spelling order, an optional modifier just after its held form, unknown names last.
function rankModifier(token: string): number {
  const isOptional = token.startsWith("[");
  const name = isOptional ? token.slice(1, -1) : token;
  const index = SPELLED_MODIFIER_TOKENS.findIndex((spelled) => spelled === name);
  return (index === -1 ? SPELLED_MODIFIER_TOKENS.length : index) * 2 + (isOptional ? 1 : 0);
}
