// Files that reach the composer outside the open dialog: a file dropped on it and a picture pasted
// into it. Each comes back to the page as a token, so page code never holds a path. A dropped
// file's path is read by the preload from the dropped `File`; a pasted picture is written by main
// to a file in its own folder, readable only by the person, and removed once the service has copied
// it into its store, or when the document that pasted it is replaced or goes. A picture a quit
// left behind lasts no longer than the next start.

import { randomUUID } from "node:crypto";
import { mkdir, opendir, rmdir, stat, unlink, writeFile } from "node:fs/promises";
import path from "node:path";

import * as z from "zod/mini";

import type { FilePathRef } from "#shared/preload-api.js";
import type { MainDiagnosticLog } from "../../services/diagnostic-log.js";
import { describeFailure } from "#shared/failure-message.js";
import { isMissingPath } from "../../services/missing-path.js";
import { readOwnedPath } from "../../operating-system/ownership.js";
import { OWNER_ONLY_FILE_MODE, OWNER_ONLY_FOLDER_MODE } from "../../services/owner-only-file.js";
import type { FilePathRefOwner, FilePathRefs } from "../file-path/refs.js";

/** Main's folder for pasted pictures, under the profile. */
export const PASTED_IMAGES_FOLDER_NAME = "pasted-images";

/** The prefix of every pasted picture's file name; the rest is a fresh id. */
const PASTED_IMAGE_FILE_PREFIX = "pasted-image-";
const pastedImageIdSchema = z.uuidv4();

const LOG_SOURCE = "main/bridge/native/file-intake";

/**
 * A token for the file the preload read off a drop. Throws a `TypeError` when the path is not an
 * absolute path to a regular file: a `File` the page built itself has no path, and a folder is
 * never an attachment.
 */
export async function refForDroppedFile(
  filePathRefs: FilePathRefs,
  owner: FilePathRefOwner,
  droppedPath: unknown,
): Promise<FilePathRef> {
  if (typeof droppedPath !== "string" || !path.isAbsolute(droppedPath)) {
    throw new TypeError("Only a file dropped from this computer can be attached.");
  }
  if (!(await stat(droppedPath)).isFile()) {
    throw new TypeError("A dropped folder cannot be attached; drop the files in it.");
  }
  return filePathRefs.mint(owner, "attach", droppedPath);
}

/** Where pasted pictures are written, and where a failed cleanup is recorded. */
export interface PastedImagesOptions {
  /** The profile folder whose earlier pictures are cleared at startup. */
  readonly folder: string;
  readonly filePathRefs: FilePathRefs;
  readonly log: Pick<MainDiagnosticLog, "write">;
}

/**
 * The pictures pasted into the composer, each written to a file under main's own folder and kept
 * until the service has copied it into its store at staging, or the document that pasted it goes.
 */
export class PastedImages {
  readonly #folder: string;
  readonly #filePathRefs: FilePathRefs;
  readonly #log: Pick<MainDiagnosticLog, "write">;
  readonly #pathsByOwner = new Map<number, string[]>();
  /** A failed preparation is tried again at the next paste. */
  #folderReady: Promise<void> | undefined;

  /** Begin clearing earlier pictures before any new paste can be saved. */
  public constructor(options: PastedImagesOptions) {
    this.#folder = options.folder;
    this.#filePathRefs = options.filePathRefs;
    this.#log = options.log;
    this.prepare().catch((failure: unknown) => {
      this.#log.write({
        level: "error",
        source: LOG_SOURCE,
        message: `Old pasted pictures could not be removed: ${describeFailure(failure)}`,
      });
    });
  }

  /**
   * Write the pasted bytes to a new file only the person can read and answer its token. Throws a
   * `TypeError` for anything but a non-empty `ArrayBuffer`, and an `Error` when the page went
   * before the picture was kept. No size bound is applied here: what is too large is refused by
   * the service's staging and by the provider, in their own words.
   */
  public async save(
    owner: FilePathRefOwner,
    bytes: unknown,
    previous?: unknown,
  ): Promise<FilePathRef> {
    if (!(bytes instanceof ArrayBuffer) || bytes.byteLength === 0) {
      throw new TypeError("A pasted picture arrives as its bytes, and never empty.");
    }
    const replaced =
      previous === undefined
        ? undefined
        : this.#filePathRefs.requirePath(owner, previous, "attach");
    // A paste during the start's preparation waits on it and fails with it.
    await this.prepare();
    const filePath = path.join(this.#folder, `${PASTED_IMAGE_FILE_PREFIX}${randomUUID()}`);
    // `wx` refuses to follow or replace anything already at the path.
    await writeFile(filePath, new Uint8Array(bytes), { mode: OWNER_ONLY_FILE_MODE, flag: "wx" });
    if (owner.isDestroyed()) {
      await this.#remove(filePath);
      throw new Error("The window the picture was pasted into has closed.");
    }
    this.#pathsOf(owner).push(filePath);
    if (replaced !== undefined) this.removeCopied(owner, [replaced]);
    return this.#filePathRefs.mint(owner, "attach", filePath);
  }

  /**
   * Remove the pictures `owner` pasted among `copiedPaths`, files the service has copied into its
   * store, so nothing reads them again. A path that is no pasted picture of `owner`'s is left.
   */
  public removeCopied(owner: FilePathRefOwner, copiedPaths: readonly string[]): void {
    const paths = this.#pathsByOwner.get(owner.id);
    for (const copiedPath of copiedPaths) {
      const index = paths?.indexOf(copiedPath) ?? -1;
      if (paths !== undefined && index !== -1) {
        paths.splice(index, 1);
        void this.#remove(copiedPath);
      }
    }
  }

  /** Wait for startup to clear earlier pictures. An erase must succeed here before it completes. */
  public prepare(): Promise<void> {
    if (this.#folderReady !== undefined) return this.#folderReady;
    const preparing = this.#prepareFolder();
    this.#folderReady = preparing;
    preparing.catch(() => {
      if (this.#folderReady === preparing) {
        this.#folderReady = undefined;
      }
    });
    return preparing;
  }

  async #prepareFolder(): Promise<void> {
    if (readOwnedPath(this.#folder, "folder") !== undefined) {
      // Never follow links or descend into a folder someone else put here, such as a backup.
      let hasOtherEntries = false;
      for await (const entry of await opendir(this.#folder)) {
        if (
          entry.isFile() &&
          entry.name.startsWith(PASTED_IMAGE_FILE_PREFIX) &&
          pastedImageIdSchema.safeParse(entry.name.slice(PASTED_IMAGE_FILE_PREFIX.length)).success
        ) {
          const image = path.join(this.#folder, entry.name);
          if (readOwnedPath(image, "privateFile") !== undefined) await unlink(image);
        } else {
          hasOtherEntries = true;
        }
      }
      if (!hasOtherEntries) await rmdir(this.#folder);
    }
    await mkdir(this.#folder, { recursive: true, mode: OWNER_ONLY_FOLDER_MODE });
  }

  #pathsOf(owner: FilePathRefOwner): string[] {
    const known = this.#pathsByOwner.get(owner.id);
    if (known !== undefined) {
      return known;
    }
    const paths: string[] = [];
    this.#pathsByOwner.set(owner.id, paths);
    // A new document holds none of the old one's tokens, so their pictures open nothing.
    owner.on("did-navigate", () => {
      for (const filePath of paths.splice(0)) {
        void this.#remove(filePath);
      }
    });
    owner.once("destroyed", () => {
      this.#pathsByOwner.delete(owner.id);
      for (const filePath of paths.splice(0)) {
        void this.#remove(filePath);
      }
    });
    return paths;
  }

  /** Remove one pasted picture; a file already gone is the outcome wanted. */
  async #remove(filePath: string): Promise<void> {
    try {
      await unlink(filePath);
    } catch (failure) {
      if (!isMissingPath(failure)) {
        this.#log.write({
          level: "error",
          source: LOG_SOURCE,
          message: `A pasted picture could not be removed: ${describeFailure(failure)}`,
        });
      }
    }
  }
}
