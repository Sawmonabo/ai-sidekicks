import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { UpdateReading } from "#renderer/store/update/reading.js";

import type { SettingsControl, SettingsControlWith } from "../../types.js";
import { RESTART_TO_FINISH } from "./updates/state-words.js";

/** The section head the update block's rows sit under. */
export const UPDATES_HEADING = "Updates";

/** Each update action has its own destination, even when the next one takes its place. */
export const UPDATE_CONTROLS: Readonly<
  Record<"check" | "download" | "cancel" | "restart", SettingsControlWith<"heading">>
> = {
  check: { id: "check-for-updates", label: "Check for updates", heading: UPDATES_HEADING },
  download: { id: "download-update", label: "Download", heading: UPDATES_HEADING },
  cancel: { id: "cancel-restart", label: "Cancel", heading: UPDATES_HEADING },
  restart: { id: "restart-to-finish", label: RESTART_TO_FINISH, heading: UPDATES_HEADING },
};

/** The rows the General page draws that search finds and read alike on every platform. */
export const GENERAL_CONTROLS: Readonly<
  Record<
    | "version"
    | "platform"
    | "architecture"
    | "language"
    | "checkForUpdatesAutomatically"
    | "automaticallyUpdateProviderClis"
    | "keepCrashReports"
    | "startOnLastModel"
    | "editor"
    | "commitTextModel"
    | "defaultCheckout",
    SettingsControl
  >
> = {
  version: { id: "version", label: "Version" },
  platform: { id: "platform", label: "Platform" },
  architecture: { id: "architecture", label: "Architecture" },
  language: { id: "language", label: "Language" },
  checkForUpdatesAutomatically: {
    id: "check-for-updates-automatically",
    label: "Check for updates automatically",
    heading: UPDATES_HEADING,
  },
  automaticallyUpdateProviderClis: {
    id: "automatically-update-provider-clis",
    label: "Automatically update provider CLIs",
    heading: UPDATES_HEADING,
  },
  keepCrashReports: {
    id: "keep-crash-reports",
    label: "Keep crash reports",
    hint: "Reports stay on this computer with personal data removed",
  },
  startOnLastModel: {
    id: "start-on-last-model",
    label: "Start a new session on the last model and effort used",
  },
  editor: { id: "editor", label: "Editor that opens files" },
  commitTextModel: {
    id: "commit-text-model",
    label: "Commit and pull request text",
    hint: "Writes the text Generate fills in",
  },
  defaultCheckout: {
    id: "default-checkout",
    label: "Default checkout for a new project session",
    hint: "Choosing a checkout when starting a session overrides this default",
  },
};

/** Search and the update block expose the action for the updater's reported step. */
export function updateControlFor(reading: UpdateReading): SettingsControl | undefined {
  if (reading.kind !== "state") return undefined;
  switch (reading.state.status) {
    case "idle":
    case "checking":
    case "rolledBack":
      return UPDATE_CONTROLS.check;
    case "available":
      return UPDATE_CONTROLS.download;
    case "waiting":
      return UPDATE_CONTROLS.cancel;
    case "ready":
      return UPDATE_CONTROLS.restart;
    default:
      return undefined;
  }
}

/** The page and its search entry use the same name for this machine. */
export function keepAwakeControlOn(bridge: PlatformBridge): SettingsControl {
  return {
    id: "keep-awake",
    label: bridge.remote
      ? "Keep the machine awake while a sidekick is working"
      : `Keep this ${bridge.app.hostWords.device} awake while a sidekick is working`,
    hint: "Closing the lid still puts it to sleep",
  };
}

/** Crash reports are kept by this install, even while it is looking at another machine. */
export function crashReportsControl(bridge: PlatformBridge): SettingsControl {
  const control = GENERAL_CONTROLS.keepCrashReports;
  return bridge.web
    ? { ...control, hint: "Reports stay on this device with personal data removed" }
    : control;
}

/** A control's hint as the row's one line, or no line where it has none. */
export function descriptionLinesOf(control: SettingsControl): readonly string[] {
  return control.hint === undefined ? [] : [control.hint];
}

/** Every row the General page draws that search finds, in the page's order. */
export function generalControlListOn(bridge: PlatformBridge): readonly SettingsControl[] {
  return [
    GENERAL_CONTROLS.version,
    GENERAL_CONTROLS.platform,
    ...(bridge.app.arch === undefined ? [] : [GENERAL_CONTROLS.architecture]),
    GENERAL_CONTROLS.language,
    ...((bridge.desktop?.local ?? bridge).update
      ? [GENERAL_CONTROLS.checkForUpdatesAutomatically]
      : []),
    GENERAL_CONTROLS.automaticallyUpdateProviderClis,
    crashReportsControl(bridge),
    GENERAL_CONTROLS.startOnLastModel,
    keepAwakeControlOn(bridge),
    GENERAL_CONTROLS.editor,
    GENERAL_CONTROLS.commitTextModel,
    GENERAL_CONTROLS.defaultCheckout,
  ];
}
