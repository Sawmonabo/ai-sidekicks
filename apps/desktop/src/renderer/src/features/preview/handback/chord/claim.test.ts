import { describe, expect, it } from "vitest";
import { chordCarriesApplicationModifier, projectClaimableChords } from "./claim.js";
describe("projectClaimableChords", () => {
  it("drops bare chords, so a mirror can never hold one", () => {
    expect(projectClaimableChords(["KeyS", "Shift+KeyS", "$mod+KeyS"])).toStrictEqual([
      "$mod+KeyS",
    ]);
  });

  it("keeps a multi-press sequence out of the mirror", () => {
    // `parseChord` refuses a sequence, so a mirrored one would be taken from the page and never
    // matched.
    expect(chordCarriesApplicationModifier("$mod+KeyK $mod+KeyB")).toBe(false);
    expect(projectClaimableChords(["$mod+KeyK $mod+KeyB"])).toStrictEqual([]);
  });
});
