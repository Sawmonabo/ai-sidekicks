// The desktop IPC and file schemas and the browser's stored choices share these exact checks.
// Both receive values from JSON or structured clone, never a class instance.
import type { KeyboardMap } from "#shared/preload-api.js";
import { KEYBOARD_MAP_TEXT_MAX_LEN } from "#shared/chord.js";
import {
  TEXT_SIZES,
  TRANSCRIPT_WIDTH_CEILING,
  TRANSCRIPT_WIDTH_FLOOR,
  type AppearanceChoice,
} from "#shared/appearance.js";
import { COLOR_SCHEMES, SYSTEM_SCHEME_PREFERENCE } from "#shared/color-scheme.js";
import { APPEARANCE_THEMES } from "#shared/theme/registry.js";

/** A saved choice includes no caller-supplied colors, only a registered theme and layout. */
export function isAppearanceChoice(value: unknown): value is AppearanceChoice {
  if (
    typeof value !== "object" ||
    !value ||
    Array.isArray(value) ||
    Object.keys(value).length !== 4 ||
    !("theme" in value && "scheme" in value && "textSize" in value && "transcriptWidth" in value)
  )
    return false;
  return (
    APPEARANCE_THEMES.some((theme) => value.theme === theme) &&
    (value.scheme === SYSTEM_SCHEME_PREFERENCE ||
      COLOR_SCHEMES.some((scheme) => value.scheme === scheme)) &&
    TEXT_SIZES.some((size) => value.textSize === size) &&
    typeof value.transcriptWidth === "number" &&
    value.transcriptWidth >= TRANSCRIPT_WIDTH_FLOOR &&
    value.transcriptWidth <= TRANSCRIPT_WIDTH_CEILING
  );
}

function keyboardText(value: unknown): boolean {
  return typeof value === "string" && value.length > 0 && value.length <= KEYBOARD_MAP_TEXT_MAX_LEN;
}

/** Matches the map file. Command registration and shortcut conflict checks run on hydration. */
export function isKeyboardMap(value: unknown): value is KeyboardMap {
  if (typeof value !== "object" || !value || Array.isArray(value)) return false;
  if (Object.getPrototypeOf(value) !== Object.prototype && Object.getPrototypeOf(value) !== null)
    return false;
  return Object.entries(value).every(
    ([id, chord]) =>
      keyboardText(id) && id !== "__proto__" && (chord === null || keyboardText(chord)),
  );
}
