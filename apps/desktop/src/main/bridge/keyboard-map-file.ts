// `keyboard-map.json` in the user-data folder holds only the rows a person changed, keyed by
// command id, each a chord or `null`. Every read goes to disk, so main keeps no copy that
// could drift. A missing file reads as the empty map and stays missing until the first write.
// Every write also writes a last good copy beside the file. A broken file (not JSON, or refused by
// the schema) is kept aside and its last good copy is put back in its place, the empty map only
// when there is no usable copy. If a file cannot be read or set aside, the original stays in
// place and the last good shortcuts serve read-only until a fresh read succeeds.
// Reads and writes run one at a time, and a write goes through a temporary file and a rename with
// owner-only permissions, so a crash mid-save never leaves half a file. Which command ids still
// name an act is the renderer's to decide.

import type { BigIntStats } from "node:fs";
import { open } from "node:fs/promises";

import type {
  SettingsFileRepair,
  SettingsFileRepairCause,
} from "@ai-sidekicks/contracts/machine/settings";
import * as z from "zod/mini";

import type { KeyboardMap, KeyboardMapReading } from "#shared/preload-api.js";
import { KEYBOARD_MAP_TEXT_MAX_LEN } from "#shared/chord.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";
import { readOwnedPath } from "../operating-system/ownership.js";
import { describeFailure } from "#shared/failure-message.js";
import { brokenFilePath, lastGoodCopyPath } from "../services/settings-file-copies.js";
import {
  writeOwnerOnlyFile,
  writeOwnerOnlyJsonFile,
  type OwnerOnlyFileOperatingSystem,
} from "../services/owner-only-file.js";

/** The file's name inside the app's user-data folder. */
export const KEYBOARD_MAP_FILE_NAME = "keyboard-map.json";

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
  #version: BigIntStats | undefined;
  #readOnly = false;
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
      if (this.#readOnly) throw new Error("Read the keyboard map before saving changes.");
      await this.#replace(map, this.#version);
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
    let copy: KeyboardMap | undefined;
    let primary: PrivateFile | undefined;
    try {
      primary = await privateFile(this.#filePath);
      if (!primary) return this.#readingOf(EMPTY_MAP);
      const parsed = parseKeyboardMapBytes(primary.bytes);
      if (parsed.outcome === "read") return this.#readingOf(parsed.map, primary.version);

      copy = await this.#readLastGoodCopy();
      await writeOwnerOnlyFile(
        brokenFilePath(this.#filePath),
        primary.bytes,
        this.#operatingSystem,
      );
      const map = copy ?? EMPTY_MAP;
      await this.#replace(map, primary.version);
      this.#repair = {
        repairedAt: this.#now().toISOString(),
        cause: parsed.cause,
        restoredFrom: copy === undefined ? "defaults" : "lastGoodCopy",
      };
      return this.#readingOf(map, this.#version);
    } catch (error) {
      this.#readOnly = true;
      this.#log.write({
        level: "warning",
        source: LOG_SOURCE,
        message: `the keyboard map could not be read or restored: ${describeFailure(error)}`,
      });
      if (!primary) {
        try {
          copy = await this.#readLastGoodCopy();
        } catch (copyError) {
          this.#log.write({
            level: "warning",
            source: LOG_SOURCE,
            message: `the last good keyboard map could not be read: ${describeFailure(copyError)}`,
          });
        }
      }
      return { map: copy ?? EMPTY_MAP, readOnlyFallback: copy ? "lastGoodCopy" : "defaults" };
    }
  }

  async #replace(map: KeyboardMap, version: BigIntStats | undefined): Promise<void> {
    await writeOwnerOnlyJsonFile(this.#filePath, map, this.#operatingSystem, () => {
      requireSameFile(version, readOwnedPath(this.#filePath, "privateFile"));
    });
    this.#version = readOwnedPath(this.#filePath, "privateFile");
  }

  async #readLastGoodCopy(): Promise<KeyboardMap | undefined> {
    const file = await privateFile(lastGoodCopyPath(this.#filePath));
    if (!file) return undefined;
    const parsed = parseKeyboardMapBytes(file.bytes);
    return parsed.outcome === "read" ? parsed.map : undefined;
  }

  #readingOf(map: KeyboardMap, version?: BigIntStats): KeyboardMapReading {
    this.#readOnly = false;
    this.#version = version;
    return this.#repair === undefined ? { map } : { map, repair: this.#repair };
  }
}

/** Leave a file changed since the last reading for the next read to resolve. */
function requireSameFile(before: BigIntStats | undefined, now: BigIntStats | undefined): void {
  if (
    before?.dev !== now?.dev ||
    before?.ino !== now?.ino ||
    before?.size !== now?.size ||
    before?.mtimeNs !== now?.mtimeNs ||
    before?.ctimeNs !== now?.ctimeNs
  ) {
    throw new Error("The keyboard map changed during a read or save.");
  }
}

interface PrivateFile {
  readonly bytes: Uint8Array;
  readonly version: BigIntStats;
}

async function privateFile(path: string): Promise<PrivateFile | undefined> {
  const version = readOwnedPath(path, "privateFile");
  if (!version) return undefined;
  const handle = await open(path, "r");
  try {
    requireSameFile(version, await handle.stat({ bigint: true }));
    const bytes = await handle.readFile();
    requireSameFile(version, readOwnedPath(path, "privateFile"));
    return { bytes, version };
  } finally {
    await handle.close();
  }
}

/** A map read from a file's text, or why the text is broken. */
type KeyboardMapText =
  | { readonly outcome: "read"; readonly map: KeyboardMap }
  | { readonly outcome: "broken"; readonly cause: SettingsFileRepairCause };

function parseKeyboardMapBytes(bytes: Uint8Array): KeyboardMapText {
  let json: unknown;
  try {
    json = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
  } catch {
    return { outcome: "broken", cause: "unparsable" };
  }
  const parsed = keyboardMapSchema.safeParse(json);
  return parsed.success
    ? { outcome: "read", map: parsed.data }
    : { outcome: "broken", cause: "schemaRefused" };
}
