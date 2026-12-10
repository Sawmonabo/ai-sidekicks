// `keyboard-map.json` in the user-data folder holds only the rows a person changed, keyed by
// command id, each a chord or `null`. Every read goes to disk, so main keeps no copy that
// could drift. A missing file reads as the empty map and stays missing until the first write.
// Every write also writes a last good copy beside the file. A broken file (not JSON, or refused by
// the schema) is kept aside and its last good copy is put back in its place, the empty map only
// when the copy cannot be read either; the repair rides on every reading until the next write.
// Reads and writes run one at a time, and a write goes through a temporary file and a rename with
// owner-only permissions, so a crash mid-save never leaves half a file. Which command ids still
// name an act is the renderer's to decide.

import { readFile, writeFile } from "node:fs/promises";

import type {
  SettingsFileRepair,
  SettingsFileRepairCause,
} from "@ai-sidekicks/contracts/machine/settings";
import * as z from "zod/mini";

import type { KeyboardMap, KeyboardMapReading } from "#shared/preload-api.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import { isMissingPath } from "../services/missing-path.js";
import { describeFailure } from "#shared/failure-message.js";
import { brokenFilePath, lastGoodCopyPath } from "../services/settings-file-copies.js";
import {
  OWNER_ONLY_FILE_MODE,
  writeOwnerOnlyJsonFile,
  type OwnerOnlyFileOperatingSystem,
} from "../services/owner-only-file.js";

/** The file's name inside the app's user-data folder. */
export const KEYBOARD_MAP_FILE_NAME = "keyboard-map.json";

/** The longest command id or chord the file admits. */
const KEYBOARD_MAP_TEXT_MAX_LEN = 256;

const keyboardMapTextSchema = z
  .string()
  .check(z.minLength(1), z.maxLength(KEYBOARD_MAP_TEXT_MAX_LEN));

const keyboardMapSchema: z.ZodMiniType<KeyboardMap> = z.record(
  keyboardMapTextSchema,
  z.nullable(keyboardMapTextSchema),
);

/** Parses a map the renderer asks to store; throws on anything that is not one. */
export function parseKeyboardMap(candidate: unknown): KeyboardMap {
  return keyboardMapSchema.parse(candidate);
}

/** Where the keyboard map file lives, the clock that stamps a repair, and the system it is on. */
export interface KeyboardMapFileOptions {
  /** The file's full path. */
  readonly filePath: string;
  readonly now: () => Date;
  readonly operatingSystem: OwnerOnlyFileOperatingSystem;
  /** Where a last good copy that could not be read or written is reported. */
  readonly log: Pick<MainDiagnosticLog, "write">;
}

const EMPTY_MAP: KeyboardMap = Object.freeze({});

const LOG_SOURCE = "main/keyboard-map";

/** Main's reader and writer for the keyboard map file. */
export class KeyboardMapFile {
  readonly #filePath: string;
  readonly #now: () => Date;
  readonly #operatingSystem: OwnerOnlyFileOperatingSystem;
  readonly #log: KeyboardMapFileOptions["log"];
  #repair: SettingsFileRepair | undefined;
  #pending: Promise<unknown> = Promise.resolve();

  public constructor(options: KeyboardMapFileOptions) {
    this.#filePath = options.filePath;
    this.#now = options.now;
    this.#operatingSystem = options.operatingSystem;
    this.#log = options.log;
  }

  /** The map as it stands, with the repair made since the last write, if any. */
  public read(): Promise<KeyboardMapReading> {
    return this.#oneAtATime(() => this.#readFromDisk());
  }

  /** Replaces the whole map and answers it as stored. */
  public write(map: KeyboardMap): Promise<KeyboardMap> {
    return this.#oneAtATime(async () => {
      await writeOwnerOnlyJsonFile(this.#filePath, map, this.#operatingSystem);
      this.#repair = undefined;
      // The map is saved; a copy that could not be written only leaves the older copy in place.
      try {
        await writeOwnerOnlyJsonFile(lastGoodCopyPath(this.#filePath), map, this.#operatingSystem);
      } catch (error) {
        this.#log.write({
          level: "warning",
          source: LOG_SOURCE,
          message: `the keyboard map's last good copy could not be written: ${describeFailure(error)}`,
        });
      }
      return map;
    });
  }

  #oneAtATime<Result>(work: () => Promise<Result>): Promise<Result> {
    const result = this.#pending.then(work);
    // The next piece of work waits for this one to settle either way; its caller still gets
    // the failure through `result`.
    this.#pending = result.then(
      () => undefined,
      () => undefined,
    );
    return result;
  }

  async #readFromDisk(): Promise<KeyboardMapReading> {
    let fileText: string;
    try {
      fileText = await readFile(this.#filePath, "utf8");
    } catch (error) {
      if (isMissingPath(error)) {
        return this.#readingOf(EMPTY_MAP);
      }
      throw error;
    }
    const parsed = parseKeyboardMapText(fileText);
    if (parsed.outcome === "broken") {
      return this.#putBackLastGoodCopy(fileText, parsed.cause);
    }
    return this.#readingOf(parsed.map);
  }

  /**
   * Keeps the broken text aside and writes the last good copy, or the empty map without one, over
   * the broken file, so the file's path is never left empty.
   */
  async #putBackLastGoodCopy(
    brokenText: string,
    cause: SettingsFileRepairCause,
  ): Promise<KeyboardMapReading> {
    const copy = await this.#readLastGoodCopy();
    await writeFile(brokenFilePath(this.#filePath), brokenText, {
      encoding: "utf8",
      mode: OWNER_ONLY_FILE_MODE,
    });
    const map = copy ?? EMPTY_MAP;
    await writeOwnerOnlyJsonFile(this.#filePath, map, this.#operatingSystem);
    this.#repair = {
      repairedAt: this.#now().toISOString(),
      cause,
      restoredFrom: copy === undefined ? "defaults" : "lastGoodCopy",
    };
    return this.#readingOf(map);
  }

  /** The last good copy, or `undefined` when it is missing or cannot be read either. */
  async #readLastGoodCopy(): Promise<KeyboardMap | undefined> {
    let copyText: string;
    try {
      copyText = await readFile(lastGoodCopyPath(this.#filePath), "utf8");
    } catch (error) {
      if (!isMissingPath(error)) {
        this.#log.write({
          level: "warning",
          source: LOG_SOURCE,
          message: `the keyboard map's last good copy could not be read: ${describeFailure(error)}`,
        });
      }
      return undefined;
    }
    const parsed = parseKeyboardMapText(copyText);
    return parsed.outcome === "read" ? parsed.map : undefined;
  }

  #readingOf(map: KeyboardMap): KeyboardMapReading {
    return this.#repair === undefined ? { map } : { map, repair: this.#repair };
  }
}

/** A map read from a file's text, or why the text is broken. */
type KeyboardMapText =
  | { readonly outcome: "read"; readonly map: KeyboardMap }
  | { readonly outcome: "broken"; readonly cause: SettingsFileRepairCause };

function parseKeyboardMapText(text: string): KeyboardMapText {
  let json: unknown;
  try {
    json = JSON.parse(text);
  } catch {
    return { outcome: "broken", cause: "unparsable" };
  }
  const parsed = keyboardMapSchema.safeParse(json);
  return parsed.success
    ? { outcome: "read", map: parsed.data }
    : { outcome: "broken", cause: "schemaRefused" };
}
