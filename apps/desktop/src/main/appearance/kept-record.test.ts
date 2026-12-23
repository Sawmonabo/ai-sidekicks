// The appearance record across a restart: a choice is written to `appearance.json`, read back
// before the next start's first window, and drives the platform scheme, the first frame's ground
// and the stamp on the served document's root. A missing, unreadable or broken file reads as the
// default appearance and never stops a start; a broken one is rewritten as it. A picked scheme is
// in force at the press and stays in force when its save fails, its cause held until a later save;
// the choices made during one write are written as their last, a View-menu pick never carries in a
// choice whose write failed, and a listener that throws stops nothing.
// The folder is flushed after each write's rename only where the operating system answers so.

import { openSync } from "node:fs";
import { chmod, mkdir, mkdtemp, open, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  DEFAULT_APPEARANCE_RECORD,
  type AppearanceChoice,
  type AppearanceGrounds,
  type AppearanceRecord,
} from "#shared/appearance.js";
import type { ColorScheme } from "#shared/color-scheme.js";
import type { MainDiagnosticEntry } from "../services/diagnostic-log.js";
import type { OwnerOnlyFileOperatingSystem } from "../services/owner-only-file.js";
import { folderFlushAnswers } from "../services/owner-only-file.test-support.js";

import { KeptAppearance } from "./kept-record.js";
import { APPEARANCE_FILE_NAME, AppearanceRecordFile } from "./record-file.js";
import { stampRootElement } from "../services/renderer/root-stamp.js";

// Spied, still writing to disk, so a case can count the folder opened for its flush.
vi.mock("node:fs", { spy: true });
vi.mock("node:fs/promises", { spy: true });

const CHOICE: AppearanceChoice = {
  theme: "graphite",
  scheme: "dark",
  textSize: 15,
  transcriptWidth: 44,
};
const GROUNDS: AppearanceGrounds = { light: "#f6f5f2", dark: "#17181a" };

let userData: string;
let filePath: string;
let logged: MainDiagnosticEntry[];

beforeEach(async () => {
  userData = await mkdtemp(path.join(tmpdir(), "sidekicks-appearance-test-"));
  filePath = path.join(userData, APPEARANCE_FILE_NAME);
  logged = [];
  vi.mocked(open).mockClear();
  vi.mocked(openSync).mockClear();
});

afterEach(async () => {
  vi.restoreAllMocks();
  await chmod(userData, 0o700);
  await rm(userData, { recursive: true, force: true });
});

/** A `nativeTheme` stand-in whose dark answer follows `themeSource`, the operating system light. */
function createNativeTheme(): { themeSource: string; shouldUseDarkColors: boolean; on(): void } {
  return {
    themeSource: "system",
    get shouldUseDarkColors(): boolean {
      return this.themeSource === "dark";
    },
    on: () => undefined,
  };
}

/** The time a repair in these cases is stamped with. */
const REPAIRED_AT = new Date("2026-12-10T21:00:00.000Z");

/** One start: the kept appearance read from this case's file, its reports in `logged`. */
function startApp(
  operatingSystem: OwnerOnlyFileOperatingSystem,
  nativeTheme = createNativeTheme(),
): KeptAppearance {
  return new KeptAppearance({
    file: new AppearanceRecordFile({
      filePath,
      log: { write: (entry) => logged.push(entry) },
      operatingSystem,
      now: () => REPAIRED_AT,
    }),
    nativeTheme: nativeTheme as never,
  });
}

/** One write a case settles by hand. */
interface HeldWrite {
  readonly record: AppearanceRecord;
  readonly land: () => void;
  readonly fail: (failure: Error) => void;
}

/**
 * A kept appearance over a file whose every write waits in `writes` until the case settles it, and
 * the record the file holds once the last write that landed is in.
 */
function startOverHeldWrites(
  nativeTheme = createNativeTheme(),
  readHost?: () => Promise<ColorScheme>,
) {
  const writes: HeldWrite[] = [];
  let fileRecord: AppearanceRecord = DEFAULT_APPEARANCE_RECORD;
  const appearance = new KeptAppearance({
    file: {
      readSync: () => ({ record: DEFAULT_APPEARANCE_RECORD }),
      write: (record) =>
        new Promise<void>((resolve, reject) => {
          const land = (): void => {
            fileRecord = record;
            resolve();
          };
          writes.push({ record, land, fail: reject });
        }),
    },
    nativeTheme: nativeTheme as never,
    ...(readHost && { host: { read: readHost, log: { write: (entry) => logged.push(entry) } } }),
  });
  let changes = 0;
  appearance.subscribe(() => {
    changes += 1;
  });
  return { appearance, writes, changeCount: () => changes, fileRecord: () => fileRecord };
}

/** How many times a write opened the record's folder, which it does only to flush it. */
function folderOpenCount(): number {
  return [...vi.mocked(open).mock.calls, ...vi.mocked(openSync).mock.calls].filter(
    ([opened]) => opened === userData,
  ).length;
}

for (const { title, operatingSystem, canRunHere } of folderFlushAnswers()) {
  describe.skipIf(!canRunHere)(`the appearance record ${title}`, () => {
    it("flushes the folder after a choice's write and a repair only where the system answers so", async () => {
      const flushes = operatingSystem.flushesFolderAfterRename ? 1 : 0;
      // A choice writes the record and its last good copy.
      await startApp(operatingSystem).choose(CHOICE, GROUNDS);
      expect(folderOpenCount()).toBe(2 * flushes);

      // A broken file is put back in the same start, through the synchronous write.
      await writeFile(filePath, "{ theme", "utf8");
      startApp(operatingSystem);
      expect(folderOpenCount()).toBe(3 * flushes);
    });

    it("is kept across a restart and drives the next start's first frame and stamp", async () => {
      await startApp(operatingSystem).choose(CHOICE, GROUNDS);

      // Readable and writable only by the person.
      expect((await stat(filePath)).mode & 0o777).toBe(0o600);

      const nativeTheme = createNativeTheme();
      const nextStart = startApp(operatingSystem, nativeTheme);

      expect(nextStart.record).toStrictEqual({ ...CHOICE, grounds: GROUNDS });
      // Set before any window exists, so the first frame resolves the kept scheme.
      expect(nativeTheme.themeSource).toBe("dark");
      expect(nextStart.ground).toBe(GROUNDS.dark);

      const stamped = stampRootElement('<!doctype html><html lang="en"><head></head></html>', {
        record: nextStart.record,
        platformScheme: "dark",
        isSafeStart: false,
      });
      expect(stamped).toBe(
        '<!doctype html><html lang="en" data-theme="graphite" data-color-scheme="dark" ' +
          'data-resolved-color-scheme="dark" ' +
          'style="font-size:15px;--meridian-transcript-width:44rem"><head></head></html>',
      );
    });

    it("puts back the last good copy of a broken file, keeps the broken one, and says so", async () => {
      const picked = { ...CHOICE, grounds: GROUNDS };
      await new AppearanceRecordFile({
        filePath,
        log: { write: (entry) => logged.push(entry) },
        operatingSystem,
        now: () => REPAIRED_AT,
      }).write(picked);
      await writeFile(filePath, "{ theme", "utf8");

      const kept = startApp(operatingSystem);

      expect(kept.record).toStrictEqual(picked);
      expect(kept.painted.repair).toStrictEqual({
        repairedAt: REPAIRED_AT.toISOString(),
        cause: "unparsable",
        restoredFrom: "lastGoodCopy",
      });
      expect(JSON.parse(await readFile(filePath, "utf8"))).toStrictEqual(picked);
      await expect(readFile(`${filePath}.bad`, "utf8")).resolves.toBe("{ theme");
      expect((await stat(filePath)).mode & 0o777).toBe(0o600);
      expect(logged).toMatchObject([{ level: "warning", source: "main/appearance" }]);
    });

    it("reads a file it cannot read or repair as the default, logging it, never stopping a start", async () => {
      // A folder where the file belongs cannot be read as one, and is left as it is.
      await mkdir(filePath);
      expect(startApp(operatingSystem).record).toStrictEqual(DEFAULT_APPEARANCE_RECORD);
      expect((await stat(filePath)).isDirectory()).toBe(true);

      // A broken file in a folder the person cannot write cannot be rewritten.
      await rm(filePath, { recursive: true });
      await writeFile(filePath, "{ theme", "utf8");
      await chmod(userData, 0o500);
      expect(startApp(operatingSystem).record).toStrictEqual(DEFAULT_APPEARANCE_RECORD);

      expect(logged.map(({ level, source }) => ({ level, source }))).toStrictEqual([
        { level: "warning", source: "main/appearance" },
        { level: "error", source: "main/appearance" },
      ]);
    });
  });
}

describe("a choice", () => {
  it("follows host changes only under System and never saves the resolved color", async () => {
    const nativeTheme = createNativeTheme();
    const host = Promise.withResolvers<ColorScheme>();
    const readHost = vi.fn(() => host.promise);
    const { appearance, writes, fileRecord } = startOverHeldWrites(nativeTheme, readHost);
    appearance.refreshSystemScheme();
    expect(readHost).toHaveBeenCalledTimes(1);
    host.resolve("dark");
    await host.promise;
    expect(appearance.resolvedScheme).toBe("dark");
    expect(appearance.scheme).toBe("system");
    expect(writes).toHaveLength(0);

    const delayed = Promise.withResolvers<ColorScheme>();
    readHost.mockReturnValueOnce(delayed.promise);
    appearance.refreshSystemScheme();
    const explicit = appearance.chooseScheme("light");
    delayed.resolve("dark");
    await delayed.promise;
    expect(appearance.resolvedScheme).toBe("light");
    writes[0]?.land();
    await explicit;

    readHost.mockResolvedValueOnce("light");
    const follow = appearance.chooseScheme("system");
    expect(appearance.resolvedScheme).toBe("dark");
    writes[1]?.land();
    await follow;
    expect(appearance.resolvedScheme).toBe("light");
    expect(fileRecord().scheme).toBe("system");
  });

  it("made during a write is written as the last of a run of quick ones", async () => {
    const { appearance, writes } = startOverHeldWrites();

    const first = appearance.choose(CHOICE, GROUNDS);
    // Made while the first is written: the middle one is never written, and the View menu's pick
    // keeps the text size and width of the choice before it.
    const middle = appearance.choose({ ...CHOICE, textSize: 20 }, GROUNDS);
    const last = appearance.chooseScheme("light");
    expect(writes.map(({ record }) => record)).toStrictEqual([{ ...CHOICE, grounds: GROUNDS }]);

    writes[0]?.land();
    await first;

    const lastRecord = { ...CHOICE, textSize: 20, scheme: "light", grounds: GROUNDS };
    expect(writes.map(({ record }) => record)).toStrictEqual([
      { ...CHOICE, grounds: GROUNDS },
      lastRecord,
    ]);
    writes[1]?.land();
    await Promise.all([middle, last]);
    expect(appearance.record).toStrictEqual(lastRecord);
  });

  it("of a scheme whose save fails stays in force with the file unchanged, its cause held until a later pick saves", async () => {
    const nativeTheme = createNativeTheme();
    const { appearance, writes, fileRecord } = startOverHeldWrites(nativeTheme);
    const picked = { ...DEFAULT_APPEARANCE_RECORD, scheme: "dark" };

    const refused = appearance.chooseScheme("dark");
    expect(appearance.painted).toStrictEqual({ record: picked, schemeSaveFailure: null });
    writes[0]?.fail(Object.assign(new Error("permission denied"), { code: "EACCES" }));
    await expect(refused).rejects.toThrow("permission denied");

    expect(appearance.painted).toStrictEqual({ record: picked, schemeSaveFailure: "noPermission" });
    expect(nativeTheme.themeSource).toBe("dark");
    expect(fileRecord()).toStrictEqual(DEFAULT_APPEARANCE_RECORD);

    // A failure whose code has no plain words holds no cause.
    const unexplained = appearance.chooseScheme("light");
    writes[1]?.fail(Object.assign(new Error("no space left on device"), { code: "ENOSPC" }));
    await expect(unexplained).rejects.toThrow("no space left on device");
    expect(appearance.painted.schemeSaveFailure).toBe("unexplained");

    const saved = appearance.chooseScheme("dark");
    writes[2]?.land();
    await saved;
    expect(appearance.painted).toStrictEqual({ record: picked, schemeSaveFailure: null });
    expect(fileRecord()).toStrictEqual(picked);
  });

  it("picked from the View menu during a write that fails is kept without the failed choice", async () => {
    const { appearance, writes } = startOverHeldWrites();

    const refused = appearance.choose({ ...CHOICE, textSize: 20 }, GROUNDS);
    const picked = appearance.chooseScheme("light");
    writes[0]?.fail(new Error("no space left on device"));
    await expect(refused).rejects.toThrow("no space left on device");

    // Built over the record kept, not over the choice the disk refused.
    const pickedRecord = { ...DEFAULT_APPEARANCE_RECORD, scheme: "light" };
    expect(writes[1]?.record).toStrictEqual(pickedRecord);
    writes[1]?.land();
    await picked;
    expect(appearance.record).toStrictEqual(pickedRecord);
  });

  it("is kept and heard by every listener when one listener throws", async () => {
    const { appearance, writes, changeCount } = startOverHeldWrites();
    const thrownLater: (() => void)[] = [];
    vi.spyOn(globalThis, "queueMicrotask").mockImplementation((callback) => {
      thrownLater.push(callback);
    });
    const listenerFailure = new Error("a window was already gone");
    appearance.subscribe(() => {
      throw listenerFailure;
    });
    let heardAfter = 0;
    appearance.subscribe(() => {
      heardAfter += 1;
    });

    // The scheme in force, so only the write tells the listeners.
    const sameScheme = { ...CHOICE, scheme: "system" } as const;
    const kept = appearance.choose(sameScheme, GROUNDS);
    writes[0]?.land();

    await expect(kept).resolves.toBeUndefined();
    expect(appearance.record).toStrictEqual({ ...sameScheme, grounds: GROUNDS });
    expect([changeCount(), heardAfter]).toStrictEqual([1, 1]);
    // The failure is not dropped: it is thrown again on its own task.
    expect(thrownLater).toHaveLength(1);
    expect(() => thrownLater[0]?.()).toThrow(listenerFailure);
  });
});
