import { rm } from "node:fs/promises";
import path from "node:path";
import { app, dialog, session } from "electron";

import type { DaemonDataEraseResponse } from "@ai-sidekicks/contracts/daemon/data";
import { APPEARANCE_FILE_NAME } from "#main/appearance/record-file.js";
import { KEYBOARD_MAP_FILE_NAME } from "#main/bridge/keyboard-map-file.js";
import { PASTED_IMAGES_FOLDER_NAME } from "#main/bridge/native/file-intake.js";
import { WINDOW_PLACES_FILE_NAME } from "#main/windows/places/file.js";
import { eraseWarnings } from "#shared/daemon/erase.js";
import { describeFailure } from "#shared/failure-message.js";
import type { MainDiagnosticLog } from "./diagnostic-log.js";
import { hasServiceData } from "./daemon/data-folder.js";
import { forgetSavedSites } from "./preview/partition.js";
import { brokenFilePath, lastGoodCopyPath } from "./settings-file-copies.js";

/** Clear only this install's desktop records. The daemon owns its data folder and leaves backups. */
export async function finishDesktopErase(
  result: DaemonDataEraseResponse,
  serviceExit: Promise<void>,
  dataFolder: string,
  log: MainDiagnosticLog,
): Promise<void> {
  const warnings = eraseWarnings(result);
  let canRestart = true;
  try {
    await serviceExit;
  } catch (error) {
    canRestart = false;
    warnings.push(`Could not confirm that the service stopped. ${describeFailure(error)}`);
  }
  try {
    if (await hasServiceData(dataFolder)) {
      warnings.push("Some service data remains. Try Erase all data again after restarting.");
    }
  } catch (error) {
    warnings.push(`Could not check for remaining service data. ${describeFailure(error)}`);
  }

  const profile = app.getPath("userData");
  const files = [APPEARANCE_FILE_NAME, KEYBOARD_MAP_FILE_NAME].flatMap((name) => {
    const file = path.join(profile, name);
    return [file, lastGoodCopyPath(file), brokenFilePath(file)];
  });
  files.push(path.join(profile, WINDOW_PLACES_FILE_NAME));
  const operations = await Promise.allSettled([
    ...files.map((file) => rm(file, { force: true })),
    rm(path.join(profile, PASTED_IMAGES_FOLDER_NAME), { recursive: true, force: true }),
    session.defaultSession.clearData(),
    forgetSavedSites(),
    log.erase(),
  ]);
  for (const operation of operations) {
    if (operation.status === "rejected") warnings.push(describeFailure(operation.reason));
  }
  if (warnings.length > 0) {
    dialog.showMessageBoxSync({
      type: "warning",
      message: "Some data could not be erased",
      detail: warnings.join("\n"),
      buttons: [canRestart ? "Restart the app" : "Close the app"],
    });
  }
  // A normal quit would write the old windows' places back into the empty profile.
  if (canRestart) app.relaunch();
  app.exit(0);
}
