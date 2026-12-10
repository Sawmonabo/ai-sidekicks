// `appearance.json` in the user-data folder: the theme, the scheme, the text size, the transcript
// width and the current theme's two grounds, written by main alone through `window.setAppearance`.
// It is read before the first window exists, so the read is synchronous, and it never stops a
// start: a missing file reads as the default appearance and stays missing until the first choice;
// an unreadable one reads as the default and is left alone. Every write also writes a last good
// copy beside the file; a broken one (not JSON, or refused by the schema) is kept aside and its
// last good copy is put back in its place, the default only when the copy cannot be read either,
// and the reading carries that repair. The last two are written to main's diagnostic log,
// a failed put-back among them.

import { readFileSync, writeFileSync } from "node:fs";

import type {
  SettingsFileRepair,
  SettingsFileRepairCause,
} from "@ai-sidekicks/contracts/machine/settings";

import * as z from "zod/mini";

import { HEX_COLOR_PATTERN } from "@ai-sidekicks/contracts/color";

import {
  DEFAULT_APPEARANCE_RECORD,
  TEXT_SIZES,
  TRANSCRIPT_WIDTH_CEILING,
  TRANSCRIPT_WIDTH_FLOOR,
  type AppearanceChoice,
  type AppearanceGrounds,
  type AppearanceRecord,
} from "#shared/appearance.js";
import { COLOR_SCHEMES, SYSTEM_SCHEME_PREFERENCE } from "#shared/color-scheme.js";
import { APPEARANCE_THEMES } from "#shared/theme/registry.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import { describeFailure } from "#shared/failure-message.js";
import { isMissingPath } from "../services/missing-path.js";
import { brokenFilePath, lastGoodCopyPath } from "../services/settings-file-copies.js";
import {
  OWNER_ONLY_FILE_MODE,
  writeOwnerOnlyJsonFileSync,
  writeOwnerOnlyJsonFile,
  type OwnerOnlyFileOperatingSystem,
} from "../services/owner-only-file.js";

/** The file's name inside the app's user-data folder. */
export const APPEARANCE_FILE_NAME = "appearance.json";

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

const appearanceRecordSchema: z.ZodMiniType<AppearanceRecord> = z.strictObject({
  ...appearanceChoiceShape,
  grounds: appearanceGroundsSchema,
});

const LOG_SOURCE = "main/appearance";

/** The record as read, and the repair the read made, if it found the file broken. */
export interface AppearanceReading {
  readonly record: AppearanceRecord;
  readonly repair?: SettingsFileRepair;
}

/**
 * Where the record lives, where a file that could not be read or repaired is reported, and the
 * system it is written on.
 */
export interface AppearanceRecordFileOptions {
  readonly filePath: string;
  readonly log: Pick<MainDiagnosticLog, "write">;
  readonly operatingSystem: OwnerOnlyFileOperatingSystem;
  /** The clock that stamps a repair. */
  readonly now: () => Date;
}

/** Main's reader and writer for the appearance record. */
export class AppearanceRecordFile {
  readonly #filePath: string;
  readonly #log: AppearanceRecordFileOptions["log"];
  readonly #operatingSystem: OwnerOnlyFileOperatingSystem;
  readonly #now: () => Date;

  public constructor(options: AppearanceRecordFileOptions) {
    this.#filePath = options.filePath;
    this.#log = options.log;
    this.#operatingSystem = options.operatingSystem;
    this.#now = options.now;
  }

  /**
   * The record as kept, or the default appearance when none is kept or the file cannot be read; a
   * broken file is put back from its last good copy first, and the reading says so. Never throws.
   */
  public readSync(): AppearanceReading {
    let fileText: string;
    try {
      fileText = readFileSync(this.#filePath, "utf8");
    } catch (error) {
      if (!isMissingPath(error)) {
        this.#log.write({
          level: "warning",
          source: LOG_SOURCE,
          message:
            "the appearance record could not be read, so the defaults are in force: " +
            describeFailure(error),
        });
      }
      return { record: DEFAULT_APPEARANCE_RECORD };
    }
    const parsed = parseAppearanceText(fileText);
    return parsed.outcome === "read"
      ? { record: parsed.record }
      : this.#putBackLastGoodCopySync(fileText, parsed.cause);
  }

  /**
   * Replaces the whole record, then its last good copy. Rejects with the file system's error for
   * the record; a copy that could not be written is logged and leaves the older copy in place.
   */
  public async write(record: AppearanceRecord): Promise<void> {
    await writeOwnerOnlyJsonFile(this.#filePath, record, this.#operatingSystem);
    try {
      await writeOwnerOnlyJsonFile(lastGoodCopyPath(this.#filePath), record, this.#operatingSystem);
    } catch (error) {
      this.#log.write({
        level: "warning",
        source: LOG_SOURCE,
        message: `the appearance record's last good copy could not be written: ${describeFailure(error)}`,
      });
    }
  }

  /** Keeps the broken text aside and writes what is put back over the broken file. */
  #putBackLastGoodCopySync(brokenText: string, cause: SettingsFileRepairCause): AppearanceReading {
    const copy = this.#readLastGoodCopySync();
    const record = copy ?? DEFAULT_APPEARANCE_RECORD;
    const repair: SettingsFileRepair = {
      repairedAt: this.#now().toISOString(),
      cause,
      restoredFrom: copy === undefined ? "defaults" : "lastGoodCopy",
    };
    try {
      writeFileSync(brokenFilePath(this.#filePath), brokenText, {
        encoding: "utf8",
        mode: OWNER_ONLY_FILE_MODE,
      });
      writeOwnerOnlyJsonFileSync(this.#filePath, record, this.#operatingSystem);
    } catch (error) {
      this.#log.write({
        level: "error",
        source: LOG_SOURCE,
        message:
          "the appearance record was broken and could not be put back; what was put back is in " +
          `force until the next choice: ${describeFailure(error)}`,
      });
      return { record, repair };
    }
    this.#log.write({
      level: "warning",
      source: LOG_SOURCE,
      message: `the appearance record was broken and its ${copy === undefined ? "defaults were" : "last good copy was"} put back`,
    });
    return { record, repair };
  }

  /** The last good copy, or `undefined` when it is missing or cannot be read either. */
  #readLastGoodCopySync(): AppearanceRecord | undefined {
    let copyText: string;
    try {
      copyText = readFileSync(lastGoodCopyPath(this.#filePath), "utf8");
    } catch (error) {
      if (!isMissingPath(error)) {
        this.#log.write({
          level: "warning",
          source: LOG_SOURCE,
          message: `the appearance record's last good copy could not be read: ${describeFailure(error)}`,
        });
      }
      return undefined;
    }
    const parsed = parseAppearanceText(copyText);
    return parsed.outcome === "read" ? parsed.record : undefined;
  }
}

/** A record read from a file's text, or why the text is broken. */
type AppearanceText =
  | { readonly outcome: "read"; readonly record: AppearanceRecord }
  | { readonly outcome: "broken"; readonly cause: SettingsFileRepairCause };

function parseAppearanceText(text: string): AppearanceText {
  let json: unknown;
  try {
    json = JSON.parse(text);
  } catch {
    return { outcome: "broken", cause: "unparsable" };
  }
  const parsed = appearanceRecordSchema.safeParse(json);
  return parsed.success
    ? { outcome: "read", record: parsed.data }
    : { outcome: "broken", cause: "schemaRefused" };
}
