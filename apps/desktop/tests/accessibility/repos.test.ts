// Audit a real virtualized diff and measure the inline diff's painted signs, which axe skips
// because they are hidden from assistive technology.

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { emulateSystemScheme } from "../helpers/media-emulation.js";
import { mountDiffPane, mountInlineDiffCard } from "./feature-mounts/repos/views.js";
import { describeViolations, runTierAxe } from "./axe-run.js";

import { applyAppearance, installMeridianTokens } from "#renderer/app/token-installation.js";
import { COLOR_SCHEMES, TEXT_CONTRAST_FLOOR } from "#renderer/styles/tokens.js";
import { contrastRatio, type SrgbColor } from "#shared/color.js";
import { DEFAULT_APPEARANCE_RECORD } from "#shared/appearance.js";
import { APPEARANCE_THEMES } from "#shared/theme/registry.js";

beforeEach(() => {
  document.location.hash = "";
  installMeridianTokens(document);
});

afterEach(async () => {
  applyAppearance(document, DEFAULT_APPEARANCE_RECORD);
  await emulateSystemScheme("light");
});

it("audits a virtualized diff over a parsed change set", async () => {
  const mounted = await mountDiffPane();
  expect(describeViolations(await runTierAxe(mounted.element))).toStrictEqual([]);
});

// Axe passes the flow's `+` and `−` by: each is hidden from assistive technology and sits on a
// translucent wash. Each sign is measured against its row's wash as Chromium composites it over the
// block's ground.
describe("accessibility — the flow diff's signs on their washes", () => {
  for (const theme of APPEARANCE_THEMES) {
    for (const scheme of COLOR_SCHEMES) {
      it(`audits the inline diff and its painted signs in ${theme} ${scheme}`, async () => {
        await emulateSystemScheme(scheme);
        applyAppearance(document, { ...DEFAULT_APPEARANCE_RECORD, theme, scheme });
        const mounted = await mountInlineDiffCard();
        expect(describeViolations(await runTierAxe(mounted.element))).toStrictEqual([]);
        const signs = [...mounted.element.querySelectorAll<HTMLElement>(".meridian-diff__sign")];
        const ratios = new Set(
          signs
            .filter((sign) => (sign.textContent ?? "") !== "")
            .map((sign) => {
              const wash = sign.parentElement as HTMLElement;
              const block = wash.closest<HTMLElement>(".meridian-diff-block") as HTMLElement;
              const ratio = contrastRatio(
                paintedColor([getComputedStyle(sign).color]),
                paintedColor([
                  getComputedStyle(block).backgroundColor,
                  getComputedStyle(wash).backgroundColor,
                ]),
              );
              return `${sign.textContent ?? ""} ${ratio >= TEXT_CONTRAST_FLOOR ? "reaches" : ratio.toFixed(2)}`;
            }),
        );
        expect([...ratios].sort()).toStrictEqual(["+ reaches", "− reaches"]);
      });
    }
  }
});

/** The color Chromium paints for `layers` laid one over another, read back from a pixel. */
function paintedColor(layers: readonly string[]): SrgbColor {
  const canvas = document.createElement("canvas");
  canvas.width = 1;
  canvas.height = 1;
  const context = canvas.getContext("2d", { willReadFrequently: true });
  if (context === null) {
    throw new Error("Chromium gave no 2D canvas context to read a painted color from.");
  }
  for (const layer of layers) {
    context.fillStyle = layer;
    context.fillRect(0, 0, 1, 1);
  }
  const [red = 0, green = 0, blue = 0] = context.getImageData(0, 0, 1, 1).data;
  return { red: red / 255, green: green / 255, blue: blue / 255 };
}
