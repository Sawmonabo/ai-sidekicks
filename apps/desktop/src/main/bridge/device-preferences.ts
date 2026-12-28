// Desktop IPC and file reads validate their device preferences at the boundary.
import * as z from "zod/mini";
import { HEX_COLOR_PATTERN } from "@ai-sidekicks/contracts/color";
import {
  CYCLE_SCHEME,
  DEFAULT_APPEARANCE_RECORD,
  type AppearanceChange,
  type AppearanceGrounds,
  type AppearanceRecord,
} from "#shared/appearance.js";
import type { KeyboardMap } from "#shared/preload-api.js";
import { isAppearanceChoice, isKeyboardMap } from "#shared/device-preferences.js";

const groundSchema = z.string().check(z.regex(new RegExp(HEX_COLOR_PATTERN)));

const { grounds: _grounds, ...defaultChoice } = DEFAULT_APPEARANCE_RECORD;

/** Check the complete shape using defaults for omitted fields, but forward only explicit edits. */
export const appearanceChoiceSchema: z.ZodMiniType<AppearanceChange> = z.custom<AppearanceChange>(
  (value: unknown) =>
    value === CYCLE_SCHEME ||
    (typeof value === "object" &&
      value !== null &&
      !Array.isArray(value) &&
      Object.keys(value).length > 0 &&
      isAppearanceChoice({ ...defaultChoice, ...value })),
);

/** The two colors main paints before the first window opens. */
export const appearanceGroundsSchema: z.ZodMiniType<AppearanceGrounds> = z.strictObject({
  light: groundSchema,
  dark: groundSchema,
});

/** The choice and its two grounds together in the appearance file. */
export const appearanceRecordSchema: z.ZodMiniType<AppearanceRecord> = z.custom<AppearanceRecord>(
  (value) => {
    if (typeof value !== "object" || !value || !("grounds" in value)) return false;
    const { grounds, ...choice } = value;
    return isAppearanceChoice(choice) && appearanceGroundsSchema.safeParse(grounds).success;
  },
);

/** Map values must be bounded command and chord strings, or explicit unbinding. */
export const keyboardMapSchema: z.ZodMiniType<KeyboardMap> = z.custom<KeyboardMap>(isKeyboardMap);
