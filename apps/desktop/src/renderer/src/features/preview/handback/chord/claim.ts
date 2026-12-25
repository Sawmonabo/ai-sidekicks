// Keystroke vocabulary for the handback: a DOM-free descriptor, the predicates that read one,
// the chord projection a main-process mirror is built from.
// Shift never makes a chord claimable, because a shift-only combination is a capital letter.
// Modifier tokens, `$mod` and the press splitter come from `lib/chord/`, not a copy.

import { splitChordTokens } from "#renderer/lib/chord/format.js";
import { CHORD_MODIFIER_TOKENS, type ChordModifierToken } from "#renderer/lib/chord/modifiers.js";

import type { PreviewChord, PreviewPlacement } from "#shared/preview.js";

/** The key and modifier flags a native view can deliver to the console. */
export type ChordDescriptor = Omit<
  PreviewChord,
  keyof PreviewPlacement | "bindingsId" | "repeat" | "phase"
> & {
  readonly repeat?: boolean;
};

/**
 * The modifier tokens that make an authored chord claimable: every chord modifier except Shift.
 * `$mod` stays because it resolves to meta on macOS and control elsewhere. A presence test, not
 * a parser; the chord parser is `registries/keybindings/chord.ts`.
 */
export const CLAIMABLE_MODIFIER_TOKENS: readonly ChordModifierToken[] =
  CHORD_MODIFIER_TOKENS.filter((token) => token !== "Shift");

/** Whether an authored chord names a modifier that makes it claimable at all. */
export function chordCarriesApplicationModifier(chord: string): boolean {
  const authored = chord.trim();
  // A sequence is refused here because `parseChord` refuses it: tinykeys spells one with a
  // space, and a sequence in the mirror would be taken from the page yet never matched.
  if (/\s/u.test(authored)) {
    return false;
  }
  // `$mod++` is a real chord that a split on `+` misreads, so use the printer's splitter.
  const { modifiers } = splitChordTokens(authored);
  const named = new Set(modifiers.map((token) => token.trim().replace(/^\[|\]$/gu, "")));
  return CLAIMABLE_MODIFIER_TOKENS.some((modifier) => named.has(modifier));
}

/**
 * The mirror as a projection of the chords it was handed. Filtering here keeps the main
 * process from ever holding a chord it must not claim: a bare `KeyS` never reaches the mirror.
 */
export function projectClaimableChords(chords: readonly string[]): readonly string[] {
  return [...new Set(chords.filter((chord) => chordCarriesApplicationModifier(chord)))].sort();
}
