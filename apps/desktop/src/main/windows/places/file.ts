// `window-places.json` in the user-data folder: which console window was used last, and where each
// window was, one entry per window keyed by its place key (`./key.ts`), holding its rectangle in
// screen coordinates, the display and its work-area origin, and whether it was maximized or
// fullscreen. It is read once, before the hidden window is built, and written whole
// when a window closes; the registry keeps in it the console windows open now, the last one
// closed, and one place per pane kind (`../registry.ts`). Read defensively: a missing or
// unreadable file reads as no window used last and no places, so the app comes up at the default
// size; a file that is not a JSON object, an entry the schema refuses and a window used last the
// frame-name grammar refuses are dropped, and the file is rewritten with what is left. Every
// failure is recorded in main's diagnostic log.

import { readFileSync } from "node:fs";

import * as z from "zod/mini";

import { isConsoleWindowId } from "#shared/window/frame-name.js";

import type { MainDiagnosticLog } from "../../services/diagnostic-log.js";
import { describeFailure } from "#shared/failure-message.js";
import { isMissingPath } from "../../services/missing-path.js";
import {
  writeOwnerOnlyJsonFileSync,
  type OwnerOnlyFileOperatingSystem,
} from "../../services/owner-only-file.js";
import { isPlainObject } from "../../services/plain-object.js";
import { paneKindOfPlaceKey } from "./key.js";

/** The file's name inside the app's user-data folder. */
export const WINDOW_PLACES_FILE_NAME = "window-places.json";

/** One window's normal rectangle, the display it was on and its maximized or fullscreen state. */
export interface WindowPlace {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  readonly display: { readonly id: number; readonly workAreaX: number; readonly workAreaY: number };
  readonly isMaximized: boolean;
  readonly isFullScreen: boolean;
}

/** What the file keeps: the console window used last, and every window's place by place key. */
export interface KeptWindowPlaces {
  /** The id of the window of session views used last, opened first at the next start. */
  readonly windowUsedLast: string | undefined;
  readonly places: ReadonlyMap<string, WindowPlace>;
}

const LOG_SOURCE = "main/windows/places/file";

const windowPlaceSchema: z.ZodMiniType<WindowPlace> = z.strictObject({
  x: z.int32(),
  y: z.int32(),
  width: z.int32().check(z.positive()),
  height: z.int32().check(z.positive()),
  display: z.strictObject({ id: z.int(), workAreaX: z.int32(), workAreaY: z.int32() }),
  isMaximized: z.boolean(),
  isFullScreen: z.boolean(),
});

/** Main's reader and writer for the window places. */
export class WindowPlaceFile {
  readonly #filePath: string;
  readonly #log: Pick<MainDiagnosticLog, "write">;
  readonly #operatingSystem: OwnerOnlyFileOperatingSystem;

  /** The file at `filePath` on `operatingSystem`, whose failures are recorded in `log`. */
  public constructor(
    filePath: string,
    log: Pick<MainDiagnosticLog, "write">,
    operatingSystem: OwnerOnlyFileOperatingSystem,
  ) {
    this.#filePath = filePath;
    this.#log = log;
    this.#operatingSystem = operatingSystem;
  }

  /**
   * What the file keeps that the schema accepts; nothing when the file cannot be read. A file
   * holding anything the schema refuses is rewritten with only what it accepts.
   */
  public readSync(): KeptWindowPlaces {
    let fileText: string;
    try {
      fileText = readFileSync(this.#filePath, "utf8");
    } catch (error) {
      if (!isMissingPath(error)) {
        this.#log.write({
          level: "warning",
          source: LOG_SOURCE,
          message: `the window places were unreadable: ${describeFailure(error)}`,
        });
      }
      return nothingKept();
    }
    let fileJson: unknown;
    try {
      fileJson = JSON.parse(fileText);
    } catch (error) {
      return this.#repairSync(
        nothingKept(),
        `the window places file is not JSON: ${describeFailure(error)}`,
      );
    }
    if (!isPlainObject(fileJson)) {
      return this.#repairSync(nothingKept(), "the window places file is not an object");
    }
    const keptPlaces = isPlainObject(fileJson["places"]) ? fileJson["places"] : {};
    const places = new Map<string, WindowPlace>();
    for (const [placeKey, entry] of Object.entries(keptPlaces)) {
      const parsed = windowPlaceSchema.safeParse(entry);
      if (parsed.success && (isConsoleWindowId(placeKey) || paneKindOfPlaceKey(placeKey))) {
        places.set(placeKey, parsed.data);
      }
    }
    const keptWindowUsedLast = fileJson["windowUsedLast"];
    const kept: KeptWindowPlaces = {
      windowUsedLast: isConsoleWindowId(keptWindowUsedLast) ? keptWindowUsedLast : undefined,
      places,
    };
    const isWhole =
      isPlainObject(fileJson["places"]) &&
      places.size === Object.keys(keptPlaces).length &&
      (keptWindowUsedLast === undefined || kept.windowUsedLast !== undefined) &&
      Object.keys(fileJson).every((key) => key === "places" || key === "windowUsedLast");
    return isWhole ? kept : this.#repairSync(kept, "the window places file held refused entries");
  }

  /**
   * Replaces the file with `kept`. Synchronous because a window's close can be the last thing
   * before the process ends. Throws the file system's error.
   */
  public writeSync(kept: KeptWindowPlaces): void {
    writeOwnerOnlyJsonFileSync(
      this.#filePath,
      { windowUsedLast: kept.windowUsedLast, places: Object.fromEntries(kept.places) },
      this.#operatingSystem,
    );
  }

  /** Rewrites the file as `kept`, recording why; a failed rewrite is recorded and `kept` stands. */
  #repairSync(kept: KeptWindowPlaces, why: string): KeptWindowPlaces {
    this.#log.write({
      level: "warning",
      source: LOG_SOURCE,
      message: `${why}; rewriting it with what it holds that is valid`,
    });
    try {
      this.writeSync(kept);
    } catch (error) {
      this.#log.write({
        level: "error",
        source: LOG_SOURCE,
        message: `the window places file could not be rewritten: ${describeFailure(error)}`,
      });
    }
    return kept;
  }
}

function nothingKept(): KeptWindowPlaces {
  return { windowUsedLast: undefined, places: new Map() };
}
