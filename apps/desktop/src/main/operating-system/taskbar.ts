import { nativeImage, type NativeImage } from "electron";

import { oklchToSrgb, resolveEmittedColor, type OklchColor } from "#shared/color.js";
import { MERIDIAN_PALETTE } from "#shared/theme/meridian.js";

// Windows paints a 16-DIP overlay. At this size a fixed, pixel-aligned digit stays legible
// without loading a font or opening a renderer just to draw into a canvas.
const SIZE = 32;
const DIGITS = [
  "111101101101111",
  "010110010010111",
  "111001111100111",
  "111001111001111",
  "101101111001001",
  "111100111001111",
  "111100111101111",
  "111001010010010",
  "111101111101111",
  "111101111001111",
];

/** The waiting count on the taskbar, or no overlay once the bell has cleared. */
export function taskbarOverlay(count: number): NativeImage | null {
  if (count === 0) {
    return null;
  }
  const { colors } = MERIDIAN_PALETTE;
  const ground = bitmapPixel(colors["amber-mark"].dark);
  const ink = bitmapPixel(colors.ground.dark);
  const bitmap = Buffer.alloc(SIZE * SIZE * 4);
  const digits = String(count);
  const columns = digits.length * 4 - 1;
  const width = Math.min(5, 26 / columns);
  const height = 4;
  for (let y = 0; y < SIZE; y++) {
    for (let x = 0; x < SIZE; x++) {
      const centerX = x + 0.5 - SIZE / 2;
      const centerY = y + 0.5 - SIZE / 2;
      if (Math.hypot(centerX, centerY) > SIZE / 2) {
        continue;
      }
      const column = Math.floor(centerX / width + columns / 2);
      const row = Math.floor(centerY / height + 2.5);
      const digit = digits[Math.floor(column / 4)];
      const isInk =
        digit !== undefined &&
        column % 4 < 3 &&
        DIGITS[Number(digit)]?.[row * 3 + (column % 4)] === "1";
      bitmap.set(isInk ? ink : ground, (y * SIZE + x) * 4);
    }
  }
  return nativeImage.createFromBitmap(bitmap, { width: SIZE, height: SIZE, scaleFactor: 2 });
}

// NativeImage's Windows bitmap is BGRA.
function bitmapPixel(color: OklchColor): number[] {
  const { red, green, blue } = oklchToSrgb(resolveEmittedColor(color));
  return [blue, green, red, 1].map((channel) => Math.round(channel * 255));
}
