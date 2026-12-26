// The built addon against the daemon's own program: a connect, a call, a subscribe, and a call
// whose params break their method's contract, refused unsent. The daemon runs on a home of the
// test's own, so its data and run folders are the test's and never the person's.

import { type ChildProcess, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

import { DAEMON_READY_LINE, ISOLATED_SERVICE_MODE } from "@ai-sidekicks/contracts/daemon/lifecycle";
import { expect, it } from "vitest";

import { DaemonInstance, type DaemonClient, type StreamEvent } from "../index.js";

/** The workspace's development build of the daemon's program. */
const DAEMON_PROGRAM = fileURLToPath(
  new URL(
    "../../../../target/debug/sidekicks-daemon" + (process.platform === "win32" ? ".exe" : ""),
    import.meta.url,
  ),
);

/** The longest the daemon may take to start, as the daemon's own tests allow it. */
const DAEMON_START_BOUND_MS = 60_000;

/**
 * Starts the daemon's program with `home` as its home and resolves once it says it is ready.
 * Rejects with what it wrote when it exits first.
 */
async function startDaemon(home: string): Promise<ChildProcess> {
  const daemon = spawn(DAEMON_PROGRAM, [ISOLATED_SERVICE_MODE, home], {
    windowsHide: true,
    stdio: ["ignore", "ignore", "pipe"],
    env: {
      HOME: home,
      TMPDIR: home,
      ...(process.platform === "win32"
        ? { SystemRoot: process.env["SystemRoot"], USERPROFILE: home, TEMP: home, TMP: home }
        : { PATH: "/usr/bin:/bin" }),
    },
  });
  const written: string[] = [];
  await new Promise<void>((resolve, reject) => {
    createInterface({ input: daemon.stderr! }).on("line", (line) => {
      written.push(line);
      if (line.includes(DAEMON_READY_LINE)) {
        resolve();
      }
    });
    daemon.once("error", reject);
    daemon.once("exit", (code, signal) => {
      reject(new Error(`The daemon ended (${String(code ?? signal)}):\n${written.join("\n")}`));
    });
  });
  return daemon;
}

it(
  "calls, subscribes and refuses params that break their contract in the wire's error shape",
  { timeout: DAEMON_START_BOUND_MS * 2 },
  async () => {
    const home = await mkdtemp(path.join(tmpdir(), "client-sdk-"));
    let daemon: ChildProcess | undefined;
    let client: DaemonClient | undefined;
    try {
      daemon = await startDaemon(home);
      const instance = new DaemonInstance(home);
      // Use the folder the daemon chose on this platform, without reading its token.
      const entries = await readdir(home, { recursive: true, withFileTypes: true });
      const token = entries.find((entry) => entry.isFile() && entry.name === "daemon.token");
      if (token === undefined) throw new Error("The isolated daemon did not publish its token.");
      const statusPath = path.join(token.parentPath, "service-status.json");
      const saved = { cannotStart: { reason: "savedSessionsUnrepaired", asideFolder: home } };
      await writeFile(statusPath, JSON.stringify(saved), { flag: "wx", mode: 0o600 });
      expect(await instance.readServiceStatus()).toStrictEqual(saved);
      await rm(statusPath);
      const connected = await instance.connect(true, () => {});
      expect(connected.error).toBeUndefined();
      client = connected.client!;

      const status = await client.call(1, "daemon.status.read", "{}", []);
      expect(status.error).toBeUndefined();
      expect(JSON.parse(status.reply!.json)).toMatchObject({
        processIdentity: { processId: daemon.pid },
      });

      const events: StreamEvent[] = [];
      const { promise: firstValue, resolve: takeFirstValue } = Promise.withResolvers<void>();
      const { promise: streamEnd, resolve: takeStreamEnd } = Promise.withResolvers<void>();
      const subscribed = await client.subscribe("daemon.retention.subscribe", "{}", [], (event) => {
        events.push(event);
        if (event.isEnd) {
          takeStreamEnd();
        } else {
          takeFirstValue();
        }
      });
      expect(subscribed.error).toBeUndefined();
      await firstValue;
      expect(JSON.parse(events[0]!.value!.json)).toStrictEqual({
        keepDiagnosticLogsDays: expect.any(Number),
        keepSessionsDays: expect.any(Number),
      });
      client.cancelStream(subscribed.streamId!);
      await streamEnd;
      expect(events.at(-1)).toMatchObject({ isEnd: true });
      expect(events.at(-1)?.error).toBeUndefined();

      const refused = await client.call(2, "daemon.status.read", "[]", []);
      expect(refused.reply).toBeUndefined();
      expect(refused.error).toBeUndefined();
      expect(refused.unsentRefusal).toStrictEqual({
        code: -32602,
        message: "The params of daemon.status.read break its contract",
        data: {
          type: "request.paramsInvalid",
          category: "invalidArgument",
          fields: { issues: [{ path: [], message: 'breaks the schema\'s "type" rule' }] },
        },
      });
    } finally {
      await client?.close();
      if (daemon !== undefined && daemon.exitCode === null && daemon.signalCode === null) {
        const exited = once(daemon, "exit");
        daemon.kill("SIGTERM");
        await exited;
      }
      await rm(home, { recursive: true, force: true });
    }
  },
);
