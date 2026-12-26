import type { AppFacts } from "#shared/app-facts.js";

import type { SettingsControl } from "../../types.js";

/** The section head the update block's rows sit under. */
export const UPDATES_HEADING = "Updates";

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
    hint: "Reports stay on this computer, with personal data stripped.",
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
    hint: "A choice made when a session is created always wins.",
  },
};

/** The page and its search entry use the same name for this machine. */
export function keepAwakeControlOn(words: AppFacts["hostWords"]): SettingsControl {
  return {
    id: "keep-awake",
    label: `Keep this ${words.device} awake while a sidekick is working`,
    hint: "Closing the lid still puts it to sleep.",
  };
}

/** A control's hint as the row's one line, or no line where it has none. */
export function descriptionLinesOf(control: SettingsControl): readonly string[] {
  return control.hint === undefined ? [] : [control.hint];
}

/** Every row the General page draws that search finds, in the page's order. */
export function generalControlListOn(words: AppFacts["hostWords"]): readonly SettingsControl[] {
  return [
    GENERAL_CONTROLS.version,
    GENERAL_CONTROLS.platform,
    GENERAL_CONTROLS.architecture,
    GENERAL_CONTROLS.language,
    GENERAL_CONTROLS.checkForUpdatesAutomatically,
    GENERAL_CONTROLS.automaticallyUpdateProviderClis,
    GENERAL_CONTROLS.keepCrashReports,
    GENERAL_CONTROLS.startOnLastModel,
    keepAwakeControlOn(words),
    GENERAL_CONTROLS.editor,
    GENERAL_CONTROLS.commitTextModel,
    GENERAL_CONTROLS.defaultCheckout,
  ];
}
