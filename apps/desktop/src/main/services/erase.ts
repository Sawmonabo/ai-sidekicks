import type { BigIntStats } from "node:fs";
import { join } from "node:path";
import { app, dialog, session } from "electron";

import type { DaemonDataEraseResponse } from "@ai-sidekicks/contracts/daemon/data";
import { APPEARANCE_FILE_NAME } from "#main/appearance/record-file.js";
import { KEYBOARD_MAP_FILE_NAME } from "#main/bridge/keyboard-map-file.js";
import type { PastedImages } from "#main/bridge/native/file-intake.js";
import { readOwnedPath } from "#main/operating-system/ownership.js";
import { WINDOW_PLACES_FILE_NAME } from "#main/windows/places/file.js";
import { eraseWarnings } from "#shared/daemon/erase.js";
import { describeFailure } from "#shared/failure-message.js";
import { acknowledgeErase, readEraseState, type EraseState } from "./daemon/data-folder.js";
import {
  MAIN_DIAGNOSTIC_LOG_FILE_NAME,
  rotatedPathFor,
  type MainDiagnosticLog,
} from "./diagnostic-log.js";
import { clearOwnerOnlyFiles } from "./owner-only-file.js";
import { relaunchArguments } from "./app-link.js";
import { forgetSavedSites } from "./preview/partition.js";
import { brokenFilePath, lastGoodCopyPath } from "./settings-file-copies.js";

/** Close every writer first. The next launch completes the same cleanup as a command-line erase. */
export async function finishDesktopErase(
  result: DaemonDataEraseResponse | undefined,
  serviceExit: Promise<void>,
  dataFolder: string,
): Promise<void> {
  const warnings =
    result === undefined
      ? ["The connection ended before the service reported which accounts were signed out."]
      : eraseWarnings(result);
  let canRestart = true;
  try {
    await serviceExit;
  } catch (error) {
    canRestart = false;
    warnings.push(`Could not confirm that the service stopped. ${describeFailure(error)}`);
  }
  try {
    if (typeof readEraseState(dataFolder) === "string") {
      warnings.push("The service did not confirm the erase. Your desktop settings were kept.");
    }
  } catch (error) {
    warnings.push(`Could not check the erase result. ${describeFailure(error)}`);
  }
  if (warnings.length > 0) {
    dialog.showMessageBoxSync({
      type: "warning",
      message: "Erase all data · Warnings",
      detail: warnings.join("\n"),
      buttons: [canRestart ? "Restart the app" : "Close the app"],
    });
  }
  // Skip normal quit so old windows cannot write their places while cleanup is pending.
  if (canRestart) app.relaunch({ args: relaunchArguments() });
  app.exit(0);
}

/** Clear saved settings before startup can read, repair or write them back. */
export function prepareDesktopProfile(dataFolder: string, logDirectory: string): EraseState {
  try {
    const state = readEraseState(dataFolder);
    if (state === "present") return state;
    const profile = app.getPath("userData");
    readOwnedPath(logDirectory, "folder");
    const log = join(logDirectory, MAIN_DIAGNOSTIC_LOG_FILE_NAME);
    readOwnedPath(log, "privateFile");
    readOwnedPath(rotatedPathFor(log), "privateFile");
    // An absent service folder expires old logs, but only the marker authorizes a profile reset.
    if (state === "missing") {
      readOwnedPath(profile, "folder");
      return state;
    }
    const files = [APPEARANCE_FILE_NAME, KEYBOARD_MAP_FILE_NAME].flatMap((name) => [
      name,
      lastGoodCopyPath(name),
      brokenFilePath(name),
    ]);
    clearOwnerOnlyFiles(profile, [...files, WINDOW_PLACES_FILE_NAME]);
    return state;
  } catch (failure) {
    reportEraseFailure(failure);
  }
}

/** Before opening a window, finish the erase. Any failure leaves the marker for the next launch. */
export async function completeDesktopErase(
  dataFolder: string,
  marker: BigIntStats,
  log: MainDiagnosticLog,
  pastedImages: PastedImages,
): Promise<void> {
  try {
    await pastedImages.prepare();
    await session.defaultSession.clearData();
    await forgetSavedSites();
    await log.drain();
    if (log.lastWriteFailure !== null) throw new Error(log.lastWriteFailure);
    acknowledgeErase(dataFolder, marker);
  } catch (failure) {
    reportEraseFailure(failure);
  }
}

function reportEraseFailure(failure: unknown): never {
  dialog.showErrorBox(
    "Could not finish clearing the app’s data",
    `${describeFailure(failure)}\nReopen the app to try again.`,
  );
  throw failure;
}
