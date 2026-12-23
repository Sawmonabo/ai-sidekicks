import type { ITheme } from "@xterm/xterm";
import type { TerminalColors } from "@ai-sidekicks/contracts/terminal";

/** The theme's ANSI colors, selection wash and extended palette for the emulator. */
export function terminalTheme(colors: TerminalColors, accent: string): ITheme {
  const [
    black,
    red,
    green,
    yellow,
    blue,
    magenta,
    cyan,
    white,
    brightBlack,
    brightRed,
    brightGreen,
    brightYellow,
    brightBlue,
    brightMagenta,
    brightCyan,
    brightWhite,
  ] = colors.palette;
  return {
    foreground: colors.foreground,
    background: colors.background,
    cursor: colors.cursor,
    cursorAccent: colors.background,
    black,
    red,
    green,
    yellow,
    blue,
    magenta,
    cyan,
    white,
    brightBlack,
    brightRed,
    brightGreen,
    brightYellow,
    brightBlue,
    brightMagenta,
    brightCyan,
    brightWhite,
    selectionBackground: accent + "66",
    selectionInactiveBackground: accent + "33",
    extendedAnsi: extendedColors(colors),
  };
}

// The eight base colors are the corners of the six-level ANSI cube. Interpolate between them,
// then between ground and text for the 24 grays, reversing luminance naturally in a light theme.
function extendedColors(colors: TerminalColors): string[] {
  const corners = colors.palette.slice(0, 8).map(channels);
  const background = channels(colors.background);
  const foreground = channels(colors.foreground);
  const palette: string[] = [];
  for (let red = 0; red < 6; red += 1) {
    for (let green = 0; green < 6; green += 1) {
      for (let blue = 0; blue < 6; blue += 1) {
        const weights = corners.map(
          (_, index) =>
            ((index & 1 ? red : 5 - red) *
              (index & 2 ? green : 5 - green) *
              (index & 4 ? blue : 5 - blue)) /
            125,
        );
        palette.push(
          paint(
            background.map((_, channel) =>
              corners.reduce((sum, corner, index) => sum + weights[index]! * corner[channel]!, 0),
            ),
          ),
        );
      }
    }
  }
  for (let level = 1; level <= 24; level += 1) {
    palette.push(
      paint(
        background.map((value, channel) => value + (foreground[channel]! - value) * (level / 25)),
      ),
    );
  }
  return palette;
}

function channels(color: string): number[] {
  return [1, 3, 5].map((start) => Number.parseInt(color.slice(start, start + 2), 16));
}

function paint(rgb: readonly number[]): string {
  return "#" + rgb.map((channel) => Math.round(channel).toString(16).padStart(2, "0")).join("");
}
