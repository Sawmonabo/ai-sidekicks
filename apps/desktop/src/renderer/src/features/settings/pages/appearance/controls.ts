import type { SchemePreference } from "#shared/color-scheme.js";
import { THEME_PALETTES, mapEveryTheme, type AppearanceTheme } from "#shared/theme/registry.js";
import type { SettingsControl } from "../../types.js";

/** The section heading for the theme swatches. */
export const THEME_HEADING = "Theme";

/** The section heading for the scheme tiles. */
export const COLOR_SCHEME_HEADING = "Color scheme";

/** The controls search finds, in the order the page draws them. */
export const APPEARANCE_CONTROLS: Readonly<
  Record<
    AppearanceTheme | SchemePreference | "textSize" | "transcriptWidth" | "screenReaderMode",
    SettingsControl
  >
> = {
  ...mapEveryTheme((theme) => ({
    id: `theme-${theme}`,
    label: THEME_PALETTES[theme].name,
    heading: THEME_HEADING,
  })),
  system: {
    id: "color-scheme-system",
    label: "System",
    heading: COLOR_SCHEME_HEADING,
  },
  light: {
    id: "color-scheme-light",
    label: "Light",
    heading: COLOR_SCHEME_HEADING,
  },
  dark: {
    id: "color-scheme-dark",
    label: "Dark",
    heading: COLOR_SCHEME_HEADING,
  },
  textSize: {
    id: "text-size",
    label: "Text size",
    hint: "Text and the space around it grow. Icons and corners stay put.",
  },
  transcriptWidth: {
    id: "transcript-width",
    label: "Transcript width",
    hint: "Sets the reading width for every session. Double-click the knob to reset.",
  },
  screenReaderMode: {
    id: "screen-reader-mode",
    label: "Simplify for a screen reader",
    hint: "Turns off motion and enables screen reader support in new terminals.",
  },
};
