import {
  DEFAULT_APPEARANCE_RECORD,
  RESOLVED_SCHEME_ATTRIBUTE,
  THEME_ATTRIBUTE,
} from "#shared/appearance.js";
import { COLOR_SCHEMES, type ColorScheme } from "#shared/color-scheme.js";
import { APPEARANCE_THEMES, type AppearanceTheme } from "#shared/theme/registry.js";

/** The scheme the stylesheet follows when the root has no resolved scheme yet. */
export const DARK_SCHEME_QUERY = "(prefers-color-scheme: dark)";

/** The theme and actual color scheme the root stylesheet uses in this window. */
export function readAppearance(ownerWindow: Window): {
  readonly theme: AppearanceTheme;
  readonly scheme: ColorScheme;
} {
  const root = ownerWindow.document.documentElement;
  const theme = root.getAttribute(THEME_ATTRIBUTE);
  const scheme = root.getAttribute(RESOLVED_SCHEME_ATTRIBUTE);
  return {
    theme: APPEARANCE_THEMES.find((name) => name === theme) ?? DEFAULT_APPEARANCE_RECORD.theme,
    scheme:
      COLOR_SCHEMES.find((name) => name === scheme) ??
      (ownerWindow.matchMedia(DARK_SCHEME_QUERY).matches ? "dark" : "light"),
  };
}
