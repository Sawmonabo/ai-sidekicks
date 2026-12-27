// The crash reporter: Crashpad writes each crash of every process the app starts to this machine
// only, and nothing is uploaded anywhere. It starts before the background service has answered, so
// its preference and the updater's are read together from the machine's settings file,
// which main may read itself only before that first answer. The service turns each dump into a
// stripped report on the machine; this module scrubs nothing, because a dump is not a report.

import { readFileSync } from "node:fs";
import path from "node:path";

import {
  MACHINE_SETTINGS_DEFAULTS,
  MACHINE_SETTINGS_FILE_PATH_SEGMENTS,
  type MachineSettings,
} from "@ai-sidekicks/contracts/machine/settings";
import { parseMachineSettingsFile } from "@ai-sidekicks/contracts/machine/settings/file";
import type { CrashReporter } from "electron";

import type { MainDiagnosticLog } from "./diagnostic-log.js";
import { describeFailure } from "#shared/failure-message.js";
import { isMissingPath } from "./missing-path.js";

/** What the crash reporter reads the settings file through and starts Crashpad with. */
export interface CrashReporterDependencies {
  readonly crashReporter: Pick<CrashReporter, "start">;
  /** The person's home folder, under which the settings file lives. */
  readonly homeDirectory: string;
  /** Reads a file as text; throws as `fs.readFileSync` does. */
  readonly readTextFile: (filePath: string) => string;
  /** Where a settings file main could not read is reported. */
  readonly reportUnreadableSettings: (message: string) => void;
}

/**
 * Starts Crashpad, keeping reports on this machine only, unless `Keep crash reports` is off. A
 * missing or broken settings file reads as the defaults, as the service reads it; a file that
 * exists and cannot be read is reported and read as the defaults too.
 */
export function startCrashReporter(
  dependencies: CrashReporterDependencies,
): Pick<MachineSettings, "updatesAutomatic"> {
  const settings = readStartupSettings(dependencies);
  if (settings.keepCrashReports) {
    dependencies.crashReporter.start({ uploadToServer: false });
  }
  return { updatesAutomatic: settings.updatesAutomatic };
}

/**
 * The crash reporter's dependencies in this process: Electron's reporter, the real file system,
 * and main's log for a settings file it could not read.
 */
export function createCrashReporterDependencies(
  crashReporter: Pick<CrashReporter, "start">,
  homeDirectory: string,
  log: Pick<MainDiagnosticLog, "write">,
): CrashReporterDependencies {
  return {
    crashReporter,
    homeDirectory,
    readTextFile: (filePath) => readFileSync(filePath, "utf8"),
    reportUnreadableSettings: (message) => {
      log.write({
        level: "error",
        source: "main/crash-reporter",
        message,
      });
    },
  };
}

function readStartupSettings(dependencies: CrashReporterDependencies): Readonly<MachineSettings> {
  const settingsPath = path.join(
    dependencies.homeDirectory,
    ...MACHINE_SETTINGS_FILE_PATH_SEGMENTS,
  );
  let fileText: string;
  try {
    fileText = dependencies.readTextFile(settingsPath);
  } catch (readFailure) {
    if (!isMissingPath(readFailure)) {
      dependencies.reportUnreadableSettings(
        `The machine's settings file could not be read, so crash reports are kept: ` +
          describeFailure(readFailure),
      );
    }
    return MACHINE_SETTINGS_DEFAULTS;
  }
  let fileJson: unknown;
  try {
    fileJson = JSON.parse(fileText);
  } catch (parseFailure) {
    // A broken file reads as the defaults; the service repairs it when it starts.
    dependencies.reportUnreadableSettings(
      `The machine's settings file is not JSON, so crash reports are kept: ` +
        describeFailure(parseFailure),
    );
    return MACHINE_SETTINGS_DEFAULTS;
  }
  // Read as the service reads it: what the file holds laid over the defaults, then checked whole.
  const settings = parseMachineSettingsFile(fileJson);
  if (settings === null) {
    dependencies.reportUnreadableSettings(
      "The machine's settings file does not match its schema, so crash reports are kept.",
    );
    return MACHINE_SETTINGS_DEFAULTS;
  }
  return settings;
}
