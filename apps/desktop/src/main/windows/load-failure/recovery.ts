// Startup and development reloads share one terminal recovery path. A failure of
// the generated document cannot start the same recovery again.

import { app, type BaseWindow, type WebContents } from "electron";

import {
  reportUnwrittenDiagnostics,
  type MainDiagnosticLog,
} from "../../services/diagnostic-log.js";
import { describeFailure } from "#shared/failure-message.js";
import type { RendererWindow } from "../factory.js";
import { buildLoadFailureUrl } from "./document.js";
import { revealWindow } from "../reveal.js";
import type { MainOperatingSystem } from "../../operating-system/contract.js";

/**
 * Main's log, drained before an exit so the reason is on disk when the process ends, and read for
 * a write that never landed.
 */
type LoadFailureLog = Pick<MainDiagnosticLog, "write" | "drain" | "lastWriteFailure">;

const LOG_SOURCE = "main/windows/load-failure";

/**
 * Exit status when a window has no document it can serve, not even the generated failure
 * document. Distinct from the other main exit codes (`1` startup failed, and the smoke probe's
 * failure codes in `../../probes/smoke.ts`) so a harness can tell them apart.
 */
export const RENDERER_UNSERVABLE_EXIT_CODE = 5;

/**
 * Renders an unknown thrown value as a bounded, single-line reason. `unknown` because a
 * rejected `loadURL` need not reject with an `Error`; newlines collapse so the reason stays one
 * log line.
 */
export function describeLoadFailure(error: unknown): string {
  return describeFailure(error).replace(/\s+/g, " ").trim();
}

/** Log a failed console load and show its reason in the otherwise hidden window. */
export function reportLoadFailure(
  { baseWindow, view }: RendererWindow,
  documentUrl: string,
  error: unknown,
  log: LoadFailureLog,
  operatingSystem: Pick<MainOperatingSystem, "unobtrusiveWindows">,
): void {
  const reason = describeLoadFailure(error);
  log.write({
    level: "error",
    source: LOG_SOURCE,
    message: `failed to load ${documentUrl}: ${reason}`,
  });
  serveLoadFailureDocument(baseWindow, view.webContents, reason, log, () => {
    revealWindow(baseWindow, { isMaximized: false, isFullScreen: false }, operatingSystem);
  });
}

/** Loads the generated failure document and reveals it, or gives up in a controlled way. */
function serveLoadFailureDocument(
  baseWindow: BaseWindow,
  webContents: WebContents,
  reason: string,
  log: LoadFailureLog,
  revealFailure: () => void,
): void {
  if (baseWindow.isDestroyed()) {
    // The user usually closed the window while its first load was still failing. A plain
    // return, not `abandonUnservableWindow`: that calls `app.exit`, which runs no `before-quit`
    // or `will-quit` handler, so a normal close would skip the quit drain and report a
    // renderer failure.
    log.write({
      level: "warning",
      source: LOG_SOURCE,
      message:
        `a window closed while its load was failing (${reason}); ` +
        "no failure document to serve.",
    });
    return;
  }

  // Inside the guarded path: building the URL percent-encodes the reason, and a hostile
  // reason can reach `encodeURIComponent`'s one throwing input. Outside this guard the
  // `URIError` would escape the `.catch` that called it and leave the window blank.
  // `buildLoadFailureUrl` already replaces unpaired surrogates; this is the second guard.
  let failureDocumentUrl: string;
  try {
    failureDocumentUrl = buildLoadFailureUrl(reason);
  } catch (urlConstructionError: unknown) {
    log.write({
      level: "error",
      source: LOG_SOURCE,
      message:
        "the load-failure URL could not be built: " + describeLoadFailure(urlConstructionError),
    });
    abandonUnservableWindow(baseWindow, reason, log);
    return;
  }

  webContents.loadURL(failureDocumentUrl).then(
    () => {
      try {
        revealFailure();
      } catch (revealError: unknown) {
        // A failure page nobody can see is no better than none.
        log.write({
          level: "error",
          source: LOG_SOURCE,
          message:
            "the load-failure document could not be shown: " + describeLoadFailure(revealError),
        });
        abandonUnservableWindow(baseWindow, reason, log);
      }
    },
    (failureDocumentError: unknown) => {
      log.write({
        level: "error",
        source: LOG_SOURCE,
        message:
          "the load-failure document could not be served: " +
          describeLoadFailure(failureDocumentError),
      });
      abandonUnservableWindow(baseWindow, reason, log);
    },
  );
}

/**
 * Destroys the window that has no document and exits the process. With not even the failure
 * document to show there is nothing to interact with, and exiting non-zero beats an invisible
 * placeholder a harness can only detect by timing out. The log is drained first, because a
 * queued append does not survive `app.exit`, and a line it could not write is said on stderr; the
 * window goes only then, so closing the last window cannot start an ordinary quit ahead of the
 * exit.
 */
function abandonUnservableWindow(
  baseWindow: BaseWindow,
  reason: string,
  log: LoadFailureLog,
): void {
  log.write({
    level: "error",
    source: LOG_SOURCE,
    message:
      `no renderer document could be served for the hidden window (${reason}); exiting ` +
      `${String(RENDERER_UNSERVABLE_EXIT_CODE)}.`,
  });
  void reportUnwrittenDiagnostics(log, (message) => {
    console.error(message);
  }).then(() => {
    if (!baseWindow.isDestroyed()) {
      baseWindow.destroy();
    }
    app.exit(RENDERER_UNSERVABLE_EXIT_CODE);
  });
}
