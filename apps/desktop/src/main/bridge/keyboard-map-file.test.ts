// A read of a missing, stored or broken file, and a write that leaves the owner-only file and its
// last good copy, the folder flushed after each rename only where the operating system answers so.

import { mkdtemp, open, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { KEYBOARD_MAP_FILE_NAME, KeyboardMapFile } from "./keyboard-map-file.js";
import type { OwnerOnlyFileOperatingSystem } from "../services/owner-only-file.js";
import { folderFlushAnswers } from "../services/owner-only-file.test-support.js";

// Spied, still writing to disk, so a case can count the folder opened for its flush.
vi.mock("node:fs/promises", { spy: true });

const REPAIRED_AT = new Date("2026-09-30T12:00:00.000Z");

let userData: string;
let filePath: string;

function keyboardMapFile(operatingSystem: OwnerOnlyFileOperatingSystem): KeyboardMapFile {
  return new KeyboardMapFile({
    filePath,
    now: () => REPAIRED_AT,
    operatingSystem,
    log: { write: () => undefined },
  });
}

/** How many times the write opened the file's folder, which it does only to flush it. */
function folderOpenCount(): number {
  return vi.mocked(open).mock.calls.filter(([opened]) => opened === userData).length;
}

beforeEach(async () => {
  vi.mocked(open).mockClear();
  userData = await mkdtemp(path.join(tmpdir(), "sidekicks-keyboard-map-test-"));
  filePath = path.join(userData, KEYBOARD_MAP_FILE_NAME);
});

afterEach(async () => {
  await rm(userData, { recursive: true, force: true });
});

for (const { title, operatingSystem, canRunHere } of folderFlushAnswers()) {
  describe.skipIf(!canRunHere)(title, () => {
    describe("reading the keyboard map", () => {
      it("reads a missing file as the empty map and leaves it missing", async () => {
        await expect(keyboardMapFile(operatingSystem).read()).resolves.toStrictEqual({ map: {} });
        await expect(readdir(userData)).resolves.toStrictEqual([]);
      });

      it("reads back what a write stored, only the rows written", async () => {
        const file = keyboardMapFile(operatingSystem);
        const stored = await file.write({
          "frame.goToSessions": "$mod+9",
          "frame.cycleColorScheme": null,
        });

        expect(stored).toStrictEqual({
          "frame.goToSessions": "$mod+9",
          "frame.cycleColorScheme": null,
        });
        await expect(keyboardMapFile(operatingSystem).read()).resolves.toStrictEqual({
          map: stored,
        });
      });

      it("puts back the last good copy of a broken file, keeps the broken one, and says so", async () => {
        const file = keyboardMapFile(operatingSystem);
        const stored = await file.write({ "frame.goToSessions": "$mod+9" });
        await writeFile(filePath, "{ not json", "utf8");

        const repaired = {
          repairedAt: REPAIRED_AT.toISOString(),
          cause: "unparsable",
          restoredFrom: "lastGoodCopy",
        };
        await expect(file.read()).resolves.toStrictEqual({ map: stored, repair: repaired });
        expect(JSON.parse(await readFile(filePath, "utf8"))).toStrictEqual(stored);
        await expect(readFile(`${filePath}.bad`, "utf8")).resolves.toBe("{ not json");
        await expect(file.read()).resolves.toStrictEqual({ map: stored, repair: repaired });
      });
    });

    describe("writing the keyboard map", () => {
      it("flushes the folder after the rename only where the system answers so", async () => {
        await keyboardMapFile(operatingSystem).write({ "frame.goToSessions": "$mod+9" });

        // The file and its last good copy, each flushed after its rename.
        expect(folderOpenCount()).toBe(operatingSystem.flushesFolderAfterRename ? 2 : 0);
      });

      it.skipIf(process.platform === "win32")(
        "leaves one whole file only the person can read or write",
        async () => {
          await keyboardMapFile(operatingSystem).write({ "frame.goToSessions": "$mod+9" });

          expect((await stat(filePath)).mode & 0o777).toBe(0o600);
          // No temporary file is left behind: only the file and its last good copy.
          expect((await readdir(userData)).sort()).toStrictEqual([
            KEYBOARD_MAP_FILE_NAME,
            `${KEYBOARD_MAP_FILE_NAME}.last-good`,
          ]);
        },
      );
    });
  });
}
