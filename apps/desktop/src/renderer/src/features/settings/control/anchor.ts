// The anchor a page body puts on a control so a link or a search hit can land on it.

import type { SettingsControl } from "../types.js";

/**
 * The attribute a page body sets on the element it draws for a findable control; its value is
 * that control's `id`, as the page's controls declare it.
 */
export const SETTINGS_CONTROL_ATTRIBUTE = "data-settings-control";

/** A group can take focus itself when its first action is unrelated to the destination. */
export const SETTINGS_FOCUS_SELF_ATTRIBUTE = "data-settings-focus-self";

/** The attribute to spread on the element a page draws for a search or link destination. */
export function settingsControlAnchor(
  control: SettingsControl,
  focus?: "self",
): {
  readonly [SETTINGS_CONTROL_ATTRIBUTE]: SettingsControl["id"];
  readonly [SETTINGS_FOCUS_SELF_ATTRIBUTE]?: "";
  readonly tabIndex?: -1;
} {
  return {
    [SETTINGS_CONTROL_ATTRIBUTE]: control.id,
    ...(focus === "self" ? ({ [SETTINGS_FOCUS_SELF_ATTRIBUTE]: "", tabIndex: -1 } as const) : {}),
  };
}
