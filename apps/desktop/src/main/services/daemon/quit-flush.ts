// Once the windows approve, quit waits for the service flush: the service, its runs and its
// shells keep running. It holds at `before-quit`, which Electron emits before the app starts
// closing its windows. The event is synchronous, so the handler cancels the quit, runs the flush,
// and quits again on the next tick; the one-shot guard lets that second `before-quit` through and
// clears itself, so if another listener cancels that quit the next attempt flushes again. A quit
// asked for while the flush runs waits on that same flush. The flush is raced against the quit's
// wait, so a service that never answers cannot keep the app open; the wait's timer is cleared once
// the race settles and is `unref()`'d so it never keeps the event loop alive. The wait is the
// daemon client's own flush bound, read from the client at each quit. The one wait bounds
// the flush and the wait for a service a stop is ending together. Main's log is drained before the
// quit goes on, so its last lines reach the file, and a log that stopped writing is reported.

import type { App } from "electron";

import {
  reportUnwrittenDiagnostics,
  type DiagnosticLogFailureReporter,
  type MainDiagnosticLog,
} from "../diagnostic-log.js";
import { describeFailure } from "#shared/failure-message.js";
import { DaemonRefusal, type ClientHelperProcess } from "./client/process.js";

const LOG_SOURCE = "main/services/daemon";

/**
 * How long the flush may take, where a flush that failed or ran out of time is recorded, and a log
 * that could not be.
 */
export interface QuitFlushOptions {
  /** A canceled editor prompt or incomplete desktop save leaves the app running. */
  readonly prepare?: () => Promise<void>;
  /** A native update has already prepared the windows. Its quit must not be intercepted. */
  readonly handedToInstaller?: () => boolean;
  /** The daemon client's flush bound as it stands at the quit, in milliseconds. */
  readonly flushWaitMs: () => number;
  readonly log: Pick<MainDiagnosticLog, "write" | "drain" | "lastWriteFailure">;
  /** Told once when the log stopped writing; main passes `console.error`. */
  readonly reportUnwrittenLog: DiagnosticLogFailureReporter;
}

/** Wait for the running service to answer `daemon.flush`. A refusal settles it.
 * Reject if the connection itself fails.
 */
export async function flushService(helper: Pick<ClientHelperProcess, "call">): Promise<void> {
  try {
    await helper.call("daemon.flush", {});
  } catch (failure) {
    if (!(failure instanceof DaemonRefusal)) {
      throw failure;
    }
  }
}

/**
 * Hold every quit until `flush` settles or the flush bound passes and main's log has
 * drained, then quit. A flush that rejects is recorded and the quit still goes ahead, so a person
 * is never left in an app that will not close. The returned reader includes the held quit.
 */
export function installQuitFlush(
  app: Pick<App, "on" | "quit">,
  flush: () => Promise<void>,
  options: QuitFlushOptions,
): () => boolean {
  let isFlushed = false;
  let isFlushing = false;

  app.on("before-quit", (event) => {
    if (options.handedToInstaller?.()) return;
    if (isFlushed) {
      isFlushed = false;
      return;
    }
    event.preventDefault();
    if (isFlushing) {
      return;
    }
    isFlushing = true;

    void (async (): Promise<void> => {
      if (options.prepare) {
        try {
          await options.prepare();
        } catch {
          isFlushing = false;
          return;
        }
      }
      const flushWaitMs = options.flushWaitMs();
      let waitTimer: NodeJS.Timeout | undefined;
      try {
        const waitEnded = new Promise<"wait-ended">((resolve) => {
          waitTimer = setTimeout(() => {
            resolve("wait-ended");
          }, flushWaitMs).unref();
        });
        if ((await Promise.race([flush(), waitEnded])) === "wait-ended") {
          options.log.write({
            level: "error",
            source: LOG_SOURCE,
            message:
              `The background service's flush did not answer within ` +
              `${String(flushWaitMs / 1000)} seconds; the app quit without it.`,
          });
        }
      } catch (failure: unknown) {
        options.log.write({
          level: "error",
          source: LOG_SOURCE,
          message: `The background service's flush failed at quit: ${describeFailure(failure)}`,
        });
      } finally {
        clearTimeout(waitTimer);
        // A queued append does not outlive the process, and these lines are the quit's record.
        await reportUnwrittenDiagnostics(options.log, options.reportUnwrittenLog);
        isFlushing = false;
        // Set before the quit is asked for again, which emits `before-quit` once more.
        isFlushed = true;
        process.nextTick(() => {
          app.quit();
        });
      }
    })();
  });
  return () => isFlushing || isFlushed;
}
