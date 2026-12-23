// Rotation is one generation at a byte ceiling measured on the file (not on one process's
// writes) and at an age, so no file outlives its keeping, and a live file already gone is nothing
// to rotate; appends never interleave, the sink creates its directory, and a failure stops the
// log and is readable afterwards. A start with no data folder deletes both files before it writes.

import { mkdtemp, readFile, rm, stat, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME } from "@ai-sidekicks/contracts/daemon/data";
import { DEFAULT_KEEP_DIAGNOSTIC_LOGS_MS } from "@ai-sidekicks/contracts/daemon/retention";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { acknowledgeErase, readEraseState } from "./daemon/data-folder.js";
import { OWNER_ONLY_FILE_MODE } from "./owner-only-file.js";
import {
  createFileSystemDiagnosticLogSink,
  createMainDiagnosticLog,
  MainDiagnosticLog,
  reportUnwrittenDiagnostics,
  type DiagnosticLogFileSink,
  type MainDiagnosticEntry,
  type MainDiagnosticLine,
  rotatedPathFor,
  toLogLine,
} from "./diagnostic-log.js";

const AT = "2026-09-08T00:00:00.000Z";

const DAY_MS = 24 * 60 * 60 * 1000;

const KEEP_MS = DEFAULT_KEEP_DIAGNOSTIC_LOGS_MS;

/** The log's clock in every case, so a written line is known to the byte. */
const STOPPED_CLOCK = (): Date => new Date(AT);

function entry(level: MainDiagnosticEntry["level"], message: string): MainDiagnosticEntry {
  return { level, source: "main/test", message };
}

/** The bytes `entry(level, message)` is written as, stamped by `STOPPED_CLOCK`. */
function lineOf(level: MainDiagnosticEntry["level"], message: string): string {
  return toLogLine({ at: AT, ...entry(level, message) });
}

/** The shipped sink, not a double: rotation is two file operations whose order matters. */
const realFileSink: DiagnosticLogFileSink = createFileSystemDiagnosticLogSink();

/** A sink whose appends always fail, with the message the failure carries. */
function rejectingSink(failureMessage: string): DiagnosticLogFileSink {
  return {
    byteCountOf: () => Promise.resolve(0),
    startOf: () => Promise.resolve(null),
    modifiedAtOf: () => Promise.resolve(null),
    appendUtf8: () => Promise.reject(new Error(failureMessage)),
    replace: () => Promise.resolve(),
    remove: () => Promise.resolve(),
  };
}

describe("main diagnostic log", () => {
  let directory = "";
  let filePath = "";

  beforeEach(async () => {
    directory = await mkdtemp(join(tmpdir(), "sidekicks-main-log-"));
    filePath = join(directory, "main.jsonl");
  });

  afterEach(async () => {
    await rm(directory, { recursive: true, force: true });
  });

  it("rotates one generation at the byte ceiling and keeps the previous file", async () => {
    const oneLine = lineOf("error", "a");
    const log = new MainDiagnosticLog({
      filePath,
      sink: realFileSink,
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      // Two lines fit; the third rotates.
      fileByteCeiling: Buffer.byteLength(oneLine, "utf8") * 2,
    });
    log.write(entry("error", "a"));
    log.write(entry("error", "a"));
    log.write(entry("error", "b"));
    await log.drain();

    expect(log.rotationCount).toBe(1);
    expect(await readFile(filePath, "utf8")).toBe(lineOf("error", "b"));
    const rotated = await readFile(rotatedPathFor(filePath), "utf8");
    expect(rotated.split("\n").filter((line) => line.length > 0)).toHaveLength(2);
  });

  it("keeps exactly one generation across a second rotation", async () => {
    const oneLine = lineOf("error", "a");
    const log = new MainDiagnosticLog({
      filePath,
      sink: realFileSink,
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      fileByteCeiling: Buffer.byteLength(oneLine, "utf8"),
    });
    log.write(entry("error", "a"));
    log.write(entry("error", "b"));
    log.write(entry("error", "c"));
    await log.drain();

    expect(log.rotationCount).toBe(2);
    expect(await readFile(filePath, "utf8")).toBe(lineOf("error", "c"));
    expect(await readFile(rotatedPathFor(filePath), "utf8")).toBe(lineOf("error", "b"));
  });

  it("appends in call order however many writes are issued at once", async () => {
    const log = new MainDiagnosticLog({
      filePath,
      sink: realFileSink,
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      fileByteCeiling: 64 * 1024,
    });
    for (let index = 0; index < 40; index += 1) {
      log.write(entry("notice", `line ${index}`));
    }
    await log.drain();

    const messages = (await readFile(filePath, "utf8"))
      .split("\n")
      .filter((line) => line.length > 0)
      .map((line) => (JSON.parse(line) as MainDiagnosticLine).message);
    expect(messages).toStrictEqual(Array.from({ length: 40 }, (_unused, index) => `line ${index}`));
  });

  it("rotates on the bytes the file holds, not the bytes one instance wrote", async () => {
    const oneLine = lineOf("error", "a");
    const fileByteCeiling = Buffer.byteLength(oneLine, "utf8") * 2;
    const beforeRestart = new MainDiagnosticLog({
      filePath,
      sink: realFileSink,
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      fileByteCeiling,
    });
    beforeRestart.write(entry("error", "a"));
    beforeRestart.write(entry("error", "a"));
    await beforeRestart.drain();
    expect(beforeRestart.rotationCount).toBe(0);

    // A restart over the file the first instance left full: the first line must rotate, since a
    // count starting at zero would let the log grow by a whole ceiling per launch.
    const afterRestart = new MainDiagnosticLog({
      filePath,
      sink: realFileSink,
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      fileByteCeiling,
    });
    afterRestart.write(entry("error", "b"));
    await afterRestart.drain();

    expect(afterRestart.rotationCount).toBe(1);
    expect(await readFile(filePath, "utf8")).toBe(lineOf("error", "b"));
    const rotated = await readFile(rotatedPathFor(filePath), "utf8");
    expect(rotated.split("\n").filter((line) => line.length > 0)).toHaveLength(2);
  });

  it("drops a file whole once it is past keeping, as it starts and as it writes", async () => {
    const at = (dayOffset: number): Date => new Date(Date.parse(AT) + dayOffset * DAY_MS);
    const logAt = (now: Date): MainDiagnosticLog =>
      new MainDiagnosticLog({
        filePath,
        sink: realFileSink,
        minimumLevel: "notice",
        now: () => now,
        fileByteCeiling: 64 * 1024,
        keepMs: KEEP_MS,
      });
    // A live file begun eight days ago and last written yesterday, and a previous file last
    // written eight days ago.
    const oldLive = toLogLine({ at: at(-8).toISOString(), ...entry("error", "old") });
    await writeFile(filePath, oldLive);
    await utimes(filePath, at(-1), at(-1));
    await writeFile(rotatedPathFor(filePath), lineOf("error", "older"));
    await utimes(rotatedPathFor(filePath), at(-8), at(-8));

    const starting = logAt(at(0));
    starting.dropPastKeeping();
    await starting.drain();

    // The start rotated the live file, its first line past keeping, and dropped the file it
    // replaced; the rotated file, last written yesterday, stays.
    await expect(stat(filePath)).rejects.toThrow();
    expect(await readFile(rotatedPathFor(filePath), "utf8")).toBe(oldLive);
    starting.write(entry("error", "b"));
    await starting.drain();
    expect(await readFile(filePath, "utf8")).toBe(lineOf("error", "b"));

    // Eight days on, the live file begun at the last start rotates at its next write, and the
    // file it replaces goes with the rotation.
    const writing = logAt(at(8));
    writing.write(entry("error", "c"));
    await writing.drain();

    expect(writing.rotationCount).toBe(1);
    expect(await readFile(rotatedPathFor(filePath), "utf8")).toBe(lineOf("error", "b"));
    // The disk stamps the file with the machine's clock; the log's clock says it was written then.
    await utimes(rotatedPathFor(filePath), at(0), at(0));

    // A start six days on keeps the live file, begun six days before, and drops the previous
    // file, last written fourteen days before.
    const restarting = logAt(at(14));
    restarting.dropPastKeeping();
    await restarting.drain();

    expect(restarting.rotationCount).toBe(0);
    expect(await readFile(filePath, "utf8")).toBe(
      toLogLine({ at: at(8).toISOString(), ...entry("error", "c") }),
    );
    await expect(stat(rotatedPathFor(filePath))).rejects.toThrow();
  });

  it("goes on writing when the live file is gone before it is due to rotate", async () => {
    let now = new Date(AT);
    const log = new MainDiagnosticLog({
      filePath,
      sink: realFileSink,
      minimumLevel: "notice",
      now: () => now,
      fileByteCeiling: 64 * 1024,
      keepMs: KEEP_MS,
    });
    log.write(entry("error", "a"));
    await log.drain();
    // Something else moved the live file away; the previous file is another launch's.
    await rm(filePath);
    await writeFile(rotatedPathFor(filePath), lineOf("error", "previous"));

    now = new Date(Date.parse(AT) + 8 * DAY_MS);
    log.write(entry("error", "b"));
    await log.drain();

    expect(log.isAccepting).toBe(true);
    expect(await readFile(filePath, "utf8")).toBe(
      toLogLine({ at: now.toISOString(), ...entry("error", "b") }),
    );
    expect(await readFile(rotatedPathFor(filePath), "utf8")).toBe(lineOf("error", "previous"));
  });

  it("creates the log folder and file, readable by the person alone", async () => {
    // `app.getPath("logs")` names a directory Electron has not necessarily made.
    const nestedFilePath = join(directory, "logs", "main.jsonl");
    const log = new MainDiagnosticLog({
      filePath: nestedFilePath,
      sink: realFileSink,
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      fileByteCeiling: 64 * 1024,
    });
    log.write(entry("error", "sidecar refused to start"));
    await log.drain();

    expect(log.writeFailureCount).toBe(0);
    expect(await readFile(nestedFilePath, "utf8")).toBe(
      lineOf("error", "sidecar refused to start"),
    );
    // Windows keeps no POSIX mode bits.
    if (process.platform !== "win32") {
      expect((await stat(nestedFilePath)).mode & 0o777).toBe(0o600);
      expect((await stat(join(directory, "logs"))).mode & 0o777).toBe(0o700);
    }
  });

  it("stops accepting on a failed write, records why, and never throws at the caller", async () => {
    const log = new MainDiagnosticLog({
      filePath,
      sink: rejectingSink("no space left on device"),
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      fileByteCeiling: 64 * 1024,
    });
    expect(() => log.write(entry("error", "first"))).not.toThrow();
    await log.drain();
    log.write(entry("error", "second"));
    await log.drain();

    expect(log.isAccepting).toBe(false);
    expect(log.writeFailureCount).toBe(1);
    expect(log.lastWriteFailure).toBe("no space left on device");
    expect(log.writtenEntryCount).toBe(0);
  });
});

describe("the first launch after a service erase", () => {
  let directory = "";

  beforeEach(async () => {
    directory = await mkdtemp(join(tmpdir(), "sidekicks-main-log-"));
    // Written now, so the first write's age rotation leaves both files where they are.
    const at = new Date().toISOString();
    await writeFile(
      join(directory, "main.jsonl"),
      toLogLine({ at, ...entry("notice", "before the erase") }),
    );
    await writeFile(
      join(directory, "main.jsonl.1"),
      toLogLine({ at, ...entry("notice", "older") }),
    );
  });

  afterEach(async () => {
    await rm(directory, { recursive: true, force: true });
  });

  it("deletes main.jsonl and main.jsonl.1 before the first write", async () => {
    const state = readEraseState(join(directory, "erased-data-folder"));
    const log = createMainDiagnosticLog(directory, state);
    log.write({ level: "error", source: "main/test", message: "after the erase" });
    await log.drain();

    const live = await readFile(join(directory, "main.jsonl"), "utf8");
    expect(live).not.toContain("before the erase");
    expect(live).toContain("after the erase");
    await expect(stat(join(directory, "main.jsonl.1"))).rejects.toThrow();
  });

  it("keeps both logs until the service marks its erase complete", async () => {
    const log = createMainDiagnosticLog(directory, readEraseState(directory));
    log.write({ level: "error", source: "main/test", message: "after the start" });
    await log.drain();

    expect(await readFile(join(directory, "main.jsonl"), "utf8")).toContain("before the erase");
    expect(await readFile(join(directory, "main.jsonl.1"), "utf8")).toContain("older");

    const marker = join(directory, DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME);
    await writeFile(marker, "unexpected", { mode: OWNER_ONLY_FILE_MODE });
    expect(() => readEraseState(directory)).toThrow("invalid");
    await writeFile(marker, "");
    const state = readEraseState(directory);
    if (typeof state === "string") throw new Error("The marker did not survive the erase.");
    const reopened = createMainDiagnosticLog(directory, state);
    await reopened.drain();
    for (const file of [join(directory, "main.jsonl"), join(directory, "main.jsonl.1")]) {
      await expect(stat(file)).rejects.toMatchObject({ code: "ENOENT" });
    }
    expect((await stat(marker)).isFile()).toBe(true);
    acknowledgeErase(directory, state);
    await expect(stat(marker)).rejects.toMatchObject({ code: "ENOENT" });
  });
});

describe("reporting what the log could not write", () => {
  let directory = "";
  let filePath = "";

  beforeEach(async () => {
    directory = await mkdtemp(join(tmpdir(), "sidekicks-main-log-"));
    filePath = join(directory, "main.jsonl");
  });

  afterEach(async () => {
    await rm(directory, { recursive: true, force: true });
  });

  it("hands a failed write to the reporter after the queue settles", async () => {
    const log = new MainDiagnosticLog({
      filePath,
      sink: rejectingSink("no space left on device"),
      minimumLevel: "notice",
      now: STOPPED_CLOCK,
      keepMs: KEEP_MS,
      fileByteCeiling: 64 * 1024,
    });
    log.write(entry("error", "startup failed"));

    const reported: string[] = [];
    await reportUnwrittenDiagnostics(log, (message) => reported.push(message));

    expect(reported).toHaveLength(1);
    expect(reported[0]).toContain("no space left on device");
  });
});
