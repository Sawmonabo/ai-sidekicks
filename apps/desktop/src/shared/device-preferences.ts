// Desktop files and browser preferences accept the same appearance and shortcuts.
import type { KeyboardMap } from "#shared/preload-api.js";
import { KEYBOARD_MAP_TEXT_MAX_LEN } from "#shared/chord.js";
import * as z from "zod/mini";

import { HEX_COLOR_PATTERN } from "@ai-sidekicks/contracts/color";

import {
  TEXT_SIZES,
  TRANSCRIPT_WIDTH_CEILING,
  TRANSCRIPT_WIDTH_FLOOR,
  type AppearanceChoice,
  type AppearanceGrounds,
  type AppearanceRecord,
} from "#shared/appearance.js";
import { COLOR_SCHEMES, SYSTEM_SCHEME_PREFERENCE } from "#shared/color-scheme.js";
import { APPEARANCE_THEMES } from "#shared/theme/registry.js";
/** A ground as the platform paints it: `#rrggbb`. */
const groundSchema = z.string().check(z.regex(new RegExp(HEX_COLOR_PATTERN)));

const appearanceChoiceShape = {
  theme: z.enum(APPEARANCE_THEMES),
  scheme: z.enum([...COLOR_SCHEMES, SYSTEM_SCHEME_PREFERENCE]),
  textSize: z.literal(TEXT_SIZES),
  transcriptWidth: z.number().check(z.gte(TRANSCRIPT_WIDTH_FLOOR), z.lte(TRANSCRIPT_WIDTH_CEILING)),
};

/** Parses the choice the renderer sends; throws on anything that is not one. */
export const appearanceChoiceSchema: z.ZodMiniType<AppearanceChoice> =
  z.strictObject(appearanceChoiceShape);

/** Parses the grounds the renderer sends; throws on anything that is not two `#rrggbb` colors. */
export const appearanceGroundsSchema: z.ZodMiniType<AppearanceGrounds> = z.strictObject({
  light: groundSchema,
  dark: groundSchema,
});

/** Validates a complete painted record before restoring it. */
export const appearanceRecordSchema: z.ZodMiniType<AppearanceRecord> = z.strictObject({
  ...appearanceChoiceShape,
  grounds: appearanceGroundsSchema,
});

const keyboardMapTextSchema = z
  .string()
  .check(z.minLength(1), z.maxLength(KEYBOARD_MAP_TEXT_MAX_LEN));

/** Only command IDs and their chosen chords may enter the device map. */
export const keyboardMapSchema: z.ZodMiniType<KeyboardMap> = z.record(
  keyboardMapTextSchema,
  z.nullable(keyboardMapTextSchema),
);
