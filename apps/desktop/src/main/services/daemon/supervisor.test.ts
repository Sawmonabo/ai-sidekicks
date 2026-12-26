// The supervisor over a scripted service behind a fake client helper and a fake clock. It probes
// once and starts the service only when no socket answers, then hands the wait to the client; a
// found service still writing its token or repairing is waited for and never started over. A
// started service that exits before it answers ends the wait with how it exited, and one still
// running once the client's wait ran out is ended by its identity. A link that stopped answering
// ends its service at once by the identity it reported, and the next start waits for that ending;
// a dropped socket stays with the client while main replaces a process known to have exited.
// The supervisor retries at the backoff's waits and gives up after five failures or a failed
// repair. Retry starts afresh, and nothing starts once the quit lets go. The handshake's answer
// and the status file's cannot-start reach the status topic.

import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import type { DaemonConnection } from "#shared/daemon/status-topic.js";
import type { MainDiagnosticLog } from "../diagnostic-log.js";
import type { DaemonLink } from "./link/status.js";
import type { DaemonSupervisor } from "./supervisor.js";
import {
  ENDING_MS,
  FOUND_SERVICE_PROCESS_ID,
  HANDSHAKE_DEADLINE_MS,
  linkToRunningService,
  linkToStartedService,
  supervisorOverScriptedService,
  type ScriptedService,
  type SupervisorUnderTest,
} from "./supervisor.test-support.js";

let under: SupervisorUnderTest;
let service: ScriptedService;
let link: DaemonLink;
let log: Pick<MainDiagnosticLog, "write">;
let supervisor: DaemonSupervisor;
let connections: DaemonConnection[];

beforeEach(() => {
  vi.useFakeTimers({ now: 0 });
  under = supervisorOverScriptedService();
  ({ service, link, log, supervisor, connections } = under);
});

afterEach(async () => {
  await supervisor.dispose();
  vi.useRealTimers();
});

describe("starting the service", () => {
  it("probes, starts the service when no socket answers, and hands the wait to the client", async () => {
    await linkToStartedService(under);

    expect(service.startTimes).toStrictEqual([0]);
    expect(service.connects).toStrictEqual([
      { at: 0, waitsForStart: false },
      { at: 0, waitsForStart: true },
    ]);
    expect(link.client).toBeDefined();
    expect(link.state).toMatchObject({
      connection: { kind: "connected" },
      startedByApp: true,
      negotiation: { compatible: true, deviceId: "device-1", behind: undefined },
    });
    expect(connections.map((connection) => connection.kind)).toStrictEqual([
      "connecting",
      "connecting",
      "starting",
      "connected",
    ]);
  });

  it("keeps a found service until its process id is reused", async () => {
    await linkToRunningService(under);
    const identity = vi.spyOn(service.helper, "readProcessIdentity");
    supervisor.linkStateChanged("reconnecting");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(identity).toHaveBeenCalledTimes(5);
    expect(service.startTimes).toStrictEqual([]);
    expect(link.state.startedByApp).toBe(false);
    service.reopenLink();
    await vi.advanceTimersByTimeAsync(0);

    supervisor.linkStateChanged("reconnecting");
    await vi.advanceTimersByTimeAsync(100);
    identity.mockRejectedValueOnce(new Error("process information unavailable"));
    await vi.advanceTimersByTimeAsync(300);
    expect(service.startTimes).toStrictEqual([]);
    identity.mockResolvedValue({
      processId: FOUND_SERVICE_PROCESS_ID,
      bootId: "boot-1",
      processStartTime: "a later start",
    });
    await vi.advanceTimersByTimeAsync(1_000);
    expect(service.startTimes).toStrictEqual([61_400]);
    expect(service.endings).toStrictEqual([]);
    expect(service.connects).toHaveLength(1);
    expect(service.links[0]?.isClosedByMain()).toBe(false);
    service.reopenLink();
    await vi.advanceTimersByTimeAsync(0);
    expect(link.state).toMatchObject({ connection: { kind: "connected" }, startedByApp: true });
  });

  it.each([
    ["still writing its token", { kind: "noToken" } as const],
    ["repairing its database file", { kind: "repairing", fields: {} } as const],
  ])("waits for a found service %s and never starts one over it", async (_case, probeAnswer) => {
    service.connectAnswer = probeAnswer;
    service.waitAnswer = { kind: "answering" };
    supervisor.start();
    await vi.advanceTimersByTimeAsync(0);

    expect(service.startTimes).toStrictEqual([]);
    expect(service.connects.map((connect) => connect.waitsForStart)).toStrictEqual([false, true]);
    expect(link.state.connection).toStrictEqual({ kind: "connected" });
  });

  it("ends the wait when the started service exits, closes the link and records how it exited", async () => {
    service.afterStart = { kind: "silent" };
    supervisor.start();
    await vi.advanceTimersByTimeAsync(0);

    service.exit(4001, { code: 3, signal: null });
    await vi.advanceTimersByTimeAsync(0);

    expect(service.endings).toStrictEqual([]);
    expect(log.write).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        message:
          "The background service did not start: The background service exited before it " +
          "answered its connect (exit code 3)",
      }),
    );
    expect(link.state.connection).toStrictEqual({ kind: "starting" });
  });

  it("ends a started service still running once the client's wait ran out, and waits for it", async () => {
    service.afterStart = { kind: "noToken" };
    supervisor.start();
    await vi.advanceTimersByTimeAsync(0);

    expect(service.endings).toStrictEqual([{ at: 0, ending: "process 4001" }]);
    // The next start waits the backoff's 100 ms, then for the ending to settle.
    service.connectAnswer = { kind: "answering" };
    await vi.advanceTimersByTimeAsync(ENDING_MS - 1);
    expect(service.connects).toHaveLength(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(service.connects.map((connect) => connect.at)).toStrictEqual([0, 0, ENDING_MS]);
  });

  it("fails a start whose status read never answers, and ends the service it started", async () => {
    service.statusReadAnswer = "silent";
    supervisor.start();

    await vi.advanceTimersByTimeAsync(HANDSHAKE_DEADLINE_MS - 1);
    expect(link.state.connection).toStrictEqual({ kind: "starting" });
    await vi.advanceTimersByTimeAsync(1);

    expect(service.links[0]?.isClosedByMain()).toBe(true);
    expect(service.endings).toStrictEqual([{ at: HANDSHAKE_DEADLINE_MS, ending: "process 4001" }]);
  });

  it("links a service on another version as one that serves reads, naming the side behind", async () => {
    service.connectAnswer = { kind: "answering", isCompatible: false };
    supervisor.start();
    await vi.advanceTimersByTimeAsync(0);

    expect(link.state).toMatchObject({
      connection: { kind: "version_incompatible" },
      negotiation: {
        compatible: false,
        daemonProtocolVersion: "2027-01-01",
        daemonSupportedProtocols: ["2027-01-01"],
        reason: "connection.version.floorExceeded",
        behind: "app",
      },
    });
  });

  it("reports an unsuccessful repair and waits for the person to retry", async () => {
    service.afterStart = undefined;
    const cannotStart = {
      reason: "savedSessionsUnrepaired",
      asideFolder: "/data/damaged-copy",
    } as const;
    service.statusFile = { cannotStart };
    supervisor.start();
    await vi.advanceTimersByTimeAsync(0);

    expect(link.state.cannotStart).toStrictEqual(cannotStart);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(service.startTimes).toStrictEqual([0]);
    expect(link.state.connection.kind).toBe("degraded");
  });
});

describe("watching the link", () => {
  it("keeps the client across a dropped socket and replaces only a child that exits", async () => {
    await linkToStartedService(under);

    supervisor.linkStateChanged("reconnecting");
    expect(link.state.connection.kind).toBe("transient_disconnect");
    await vi.advanceTimersByTimeAsync(100);
    expect(service.startTimes).toStrictEqual([0]);
    service.exit(4001, { code: null, signal: "SIGKILL" });
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(100);
    expect(service.startTimes).toStrictEqual([0, 200]);
    service.exit(4002, { code: 3, signal: null });
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(300);
    expect(service.startTimes).toStrictEqual([0, 200, 500]);
    expect(service.connects).toHaveLength(2);
    service.reopenLink(false);
    await vi.advanceTimersByTimeAsync(0);
    expect(link.state).toMatchObject({
      connection: { kind: "version_incompatible" },
      negotiation: { compatible: false, behind: "app", daemonProtocolVersion: "2027-01-01" },
      startedByApp: true,
    });

    supervisor.linkStateChanged("reconnecting");
    service.runningProcessId = FOUND_SERVICE_PROCESS_ID;
    service.reopenLink();
    await vi.advanceTimersByTimeAsync(0);

    expect(service.endings).toStrictEqual([]);
    expect(service.links[0]?.isClosedByMain()).toBe(false);
    expect(link.state.connection).toStrictEqual({ kind: "connected" });
    expect(link.state.negotiation).toMatchObject({ compatible: true, behind: undefined });
    expect(link.state.startedByApp).toBe(false);
  });

  it.each([
    { management: "app-managed", isExternallyManaged: false },
    { management: "externally managed", isExternallyManaged: true },
  ])("reconnects a lost link to an $management service", async ({ isExternallyManaged }) => {
    const tested = isExternallyManaged ? supervisorOverScriptedService(true) : under;
    if (isExternallyManaged) {
      onTestFinished(async () => await tested.supervisor.dispose());
    }
    const { service, link } = tested;
    await linkToRunningService(tested);
    service.connectAnswer = { kind: "absent" };

    service.loseLink();

    await vi.advanceTimersByTimeAsync(0);
    expect(service.endings).toStrictEqual(
      isExternallyManaged ? [] : [{ at: 0, ending: `process ${String(FOUND_SERVICE_PROCESS_ID)}` }],
    );
    expect(service.links[0]?.isClosedByMain()).toBe(true);
    expect(link.client).toBeUndefined();
    expect(link.state.connection.kind).toBe("transient_disconnect");

    if (isExternallyManaged) {
      await vi.advanceTimersByTimeAsync(100);
      expect(service.connects.map((connect) => connect.at)).toStrictEqual([0, 100]);
      expect(service.startTimes).toStrictEqual([]);
      service.connectAnswer = { kind: "answering" };
      await vi.advanceTimersByTimeAsync(300);
      expect(service.connects.map((connect) => connect.at)).toStrictEqual([0, 100, 400]);
      expect(service.endings).toStrictEqual([]);
      expect(service.startTimes).toStrictEqual([]);
      vi.spyOn(service.helper, "readProcessIdentity").mockResolvedValue(undefined);
      tested.supervisor.linkStateChanged("reconnecting");
      await vi.advanceTimersByTimeAsync(100);
      expect(service.startTimes).toStrictEqual([]);
      expect(service.links[1]?.isClosedByMain()).toBe(false);
      service.reopenLink();
      await vi.advanceTimersByTimeAsync(0);
    } else {
      // The app waits for the ending, which can outlast its first retry delay.
      await vi.advanceTimersByTimeAsync(ENDING_MS - 1);
      expect(service.startTimes).toStrictEqual([]);
      await vi.advanceTimersByTimeAsync(1);
      expect(service.startTimes).toStrictEqual([ENDING_MS]);
    }

    expect(link.state.connection).toStrictEqual({ kind: "connected" });
  });

  it.each(["helper exit", "device change"])(
    "reconnects after %s without ending a service",
    async (cause) => {
      await linkToRunningService(under);

      service.connectAnswer = { kind: "answering", deviceId: "device-2" };
      if (cause === "helper exit") service.exitHelper();
      else supervisor.linkStateChanged("deviceChanged");
      expect(link.state.connection).toStrictEqual({
        kind: "transient_disconnect",
        attempt: 1,
        attemptLimit: 5,
      });
      await vi.advanceTimersByTimeAsync(100);

      expect(service.endings).toStrictEqual([]);
      expect(service.connects.map((connect) => connect.at)).toStrictEqual([0, 100]);
      expect(link.state.connection).toStrictEqual({ kind: "connected" });
      expect(link.state.negotiation?.deviceId).toBe("device-2");
    },
  );
});

describe("bringing the service back", () => {
  it("starts again at 100, 300, 1000, 3000 and 10000 ms, and stops after five failed starts", async () => {
    service.afterStart = undefined;
    supervisor.start();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(service.startTimes).toStrictEqual([0, 100, 400, 1_400, 4_400]);
    expect(link.state.connection).toStrictEqual({
      kind: "degraded",
      attemptLimit: 5,
      lastError: "spawn sidekicks-daemon ENOENT",
    });
  });

  it("starts at once again on Retry, with a full set of attempts", async () => {
    service.afterStart = undefined;
    supervisor.start();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(link.state.connection.kind).toBe("degraded");

    service.afterStart = { kind: "answering" };
    supervisor.requestStart();
    await vi.advanceTimersByTimeAsync(0);

    expect(service.startTimes).toStrictEqual([0, 100, 400, 1_400, 4_400, 60_000]);
    expect(link.state.connection).toStrictEqual({ kind: "connected" });
  });

  it("starts nothing once let go at quit, even with a start pending, and ends the helper", async () => {
    await linkToRunningService(under);
    service.connectAnswer = { kind: "absent" };
    service.exitHelper();

    await supervisor.dispose();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(service.isHelperDisposed).toBe(true);
    expect(service.connects).toHaveLength(1);
    expect(service.startTimes).toStrictEqual([]);
  });
});
