import type { SpokenInsertion } from "#renderer/services/voice/controller.js";
/** Keep punctuation next to the word to its left when inserting settled or tentative speech. */
export function insertSpeech(
  draft: SpokenInsertion,
  settled: string,
  partial: string,
): {
  readonly before: string;
  readonly interim: string;
  readonly after: string;
  readonly text: string;
} {
  const left = draft.text.slice(0, draft.start);
  const right = draft.text.slice(draft.end);
  const words = settled.trim();
  const interim = partial.trim();
  const gap = left && !/\s$/u.test(left) && (words || interim) ? " " : "";
  const before = left + gap + words + (words && interim ? " " : "");
  const after = (right && !/^[\s,.;:!?]/u.test(right) && (words || interim) ? " " : "") + right;
  return { before, interim, after, text: before + interim + after };
}

const segments = new Intl.Segmenter(undefined, { granularity: "word" });

/** Count whole words even when the language has no space between them. */
export function hasThreeWords(text: string): boolean {
  let count = 0;
  for (const part of segments.segment(text)) if (part.isWordLike && ++count === 3) return true;
  return false;
}
