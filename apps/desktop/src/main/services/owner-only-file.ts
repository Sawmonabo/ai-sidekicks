// Main's own files under the user-data folder (the keyboard map, the appearance record, the
// window places) are written whole and readable only by the person. A write goes through a
// flushed temporary file renamed over the real one, and the folder is flushed after the rename, so
// a reader sees the old file or the new and a crash mid-save never leaves half a file or loses the
// rename, on a system whose rename needs that flush to reach the disk.

import { randomBytes } from "node:crypto";
import {
  closeSync,
  fsyncSync,
  mkdirSync,
  opendirSync,
  openSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { mkdir, open, rename, rm } from "node:fs/promises";
import { dirname, join } from "node:path";
import { readOwnedPath } from "../operating-system/ownership.js";

/** What a write takes from the operating system it runs on. */
export interface OwnerOnlyFileOperatingSystem {
  /**
   * Whether a folder is flushed after a file is renamed into it, so a crash cannot lose the rename;
   * a system whose rename is on disk when it returns has no folder to flush.
   */
  readonly flushesFolderAfterRename: boolean;
}

/** The mode of a file main writes: read and written by the person alone. */
export const OWNER_ONLY_FILE_MODE = 0o600;

/** The mode of a folder main makes: opened by the person alone. */
export const OWNER_ONLY_FOLDER_MODE = 0o700;

const TEMPORARY_NAME_BYTES = 8;
const temporarySuffix = new RegExp(`\\.[a-f0-9]{${String(TEMPORARY_NAME_BYTES * 2)}}\\.tmp$`, "u");

/** Remove the named records and any unfinished writes to them before opening those records. */
export function clearOwnerOnlyFiles(folder: string, names: readonly string[]): void {
  if (readOwnedPath(folder, "folder") === undefined) return;
  const directory = opendirSync(folder);
  try {
    for (let entry = directory.readSync(); entry !== null; entry = directory.readSync()) {
      if (!names.includes(entry.name.replace(temporarySuffix, ""))) continue;
      const file = join(folder, entry.name);
      if (readOwnedPath(file, "privateFile") !== undefined) rmSync(file, { force: true });
    }
  } finally {
    directory.closeSync();
  }
}

/**
 * Write `value` as pretty-printed JSON to `filePath`, atomically and readable only by the
 * person, making the folder if it is missing. Rejects with the file system's error, or with an
 * `AggregateError` holding it and the failure to remove the temporary file.
 */
export async function writeOwnerOnlyJsonFile(
  filePath: string,
  value: unknown,
  operatingSystem: OwnerOnlyFileOperatingSystem,
  beforeRename?: () => void,
): Promise<void> {
  await writeOwnerOnlyFile(filePath, jsonText(value), operatingSystem, beforeRename);
}

/** Keep exact bytes, including a broken file's undecodable text, with the same private rename. */
export async function writeOwnerOnlyFile(
  filePath: string,
  contents: string | Uint8Array | AsyncIterable<Uint8Array>,
  operatingSystem: OwnerOnlyFileOperatingSystem,
  beforeRename?: () => void | Promise<void>,
): Promise<void> {
  await mkdir(dirname(filePath), { recursive: true, mode: OWNER_ONLY_FOLDER_MODE });
  const temporaryPath = temporaryPathFor(filePath);
  const handle = await open(temporaryPath, "wx", OWNER_ONLY_FILE_MODE);
  try {
    try {
      await handle.writeFile(contents);
      await handle.sync();
    } finally {
      await handle.close();
    }
    const verification = beforeRename?.();
    if (verification) await verification;
    await rename(temporaryPath, filePath);
  } catch (error) {
    try {
      await rm(temporaryPath, { force: true });
    } catch (cleanupFailure) {
      throw leftBehind(error, cleanupFailure);
    }
    throw error;
  }
  if (operatingSystem.flushesFolderAfterRename) {
    const folder = await open(dirname(filePath), "r");
    try {
      await folder.sync();
    } finally {
      await folder.close();
    }
  }
}

/**
 * The same write, finished before it returns: for a moment the process may end right after,
 * such as a window's close during a quit, where a pending write would be cut off. Throws as the
 * write rejects.
 */
export function writeOwnerOnlyJsonFileSync(
  filePath: string,
  value: unknown,
  operatingSystem: OwnerOnlyFileOperatingSystem,
): void {
  mkdirSync(dirname(filePath), { recursive: true, mode: OWNER_ONLY_FOLDER_MODE });
  const temporaryPath = temporaryPathFor(filePath);
  const descriptor = openSync(temporaryPath, "wx", OWNER_ONLY_FILE_MODE);
  try {
    try {
      writeFileSync(descriptor, jsonText(value), "utf8");
      fsyncSync(descriptor);
    } finally {
      closeSync(descriptor);
    }
    renameSync(temporaryPath, filePath);
  } catch (error) {
    try {
      rmSync(temporaryPath, { force: true });
    } catch (cleanupFailure) {
      throw leftBehind(error, cleanupFailure);
    }
    throw error;
  }
  if (operatingSystem.flushesFolderAfterRename) {
    const folder = openSync(dirname(filePath), "r");
    try {
      fsyncSync(folder);
    } finally {
      closeSync(folder);
    }
  }
}

// The write's own failure first, so a caller reads why it failed, and then the temporary file's.
function leftBehind(writeFailure: unknown, cleanupFailure: unknown): AggregateError {
  return new AggregateError(
    [writeFailure, cleanupFailure],
    "The file was not written, and its temporary file could not be removed.",
    { cause: writeFailure },
  );
}

function temporaryPathFor(filePath: string): string {
  return `${filePath}.${randomBytes(TEMPORARY_NAME_BYTES).toString("hex")}.tmp`;
}

function jsonText(value: unknown): string {
  return `${JSON.stringify(value, null, 2)}\n`;
}
