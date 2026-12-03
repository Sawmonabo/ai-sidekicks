// One replaced pair's word comparison: both sides read off one alignment, whitespace kept.

import { describe, expect, it } from "vitest";

import { intralineSegments } from "./word-alignment.js";

describe("intralineSegments", () => {
  it("marks a long stretch changed whole once its edits pass the bound, rather than aligning it", () => {
    // Two words, each repeated two thousand times, share no word, so no unique word splits the
    // stretch and an exact alignment would walk millions of steps to keep only the spaces.
    const previousText = Array.from({ length: 2000 }, () => "alpha").join(" ");
    const nextText = Array.from({ length: 2000 }, () => "beta").join(" ");
    const pair = intralineSegments(previousText, nextText);
    expect(pair.deleted).toStrictEqual([{ text: previousText, changed: true }]);
    expect(pair.inserted).toStrictEqual([{ text: nextText, changed: true }]);
  });
});
