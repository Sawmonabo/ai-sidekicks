// The General page: the facts about this build, the update block and the crash-report switch,
// then what a new session starts from and the machine's other preferences.
//
// Each `app` value is a string the main process chose, so it renders through `WireFigure`:
// verbatim, in mono, never re-cased or abbreviated. The update block draws the window's one
// reading of the updater, which the window binds, and this page's machine-settings binding. The
// page reads the providers' models once, for the commit text choice and the line naming the last
// model used, which waits for that read and names the model by its id where the read left it out.
// Every row kept in the settings file stands from the first frame with its label, reading
// `Loading…` or the failed read with `Try again` in its control's place until the file is read, so
// none shows a value the file does not hold and the page does not move when the read lands; the
// rows read the page's one loading delay, so the page arms one timer for them. A refused write
// leaves its control where it was and draws the refusal in the strip under it, with `Try again`
// sending the same change again.

import type { ReactNode } from "react";

import {
  MACHINE_SETTINGS_DEFAULTS,
  type LastLeadModel,
} from "@ai-sidekicks/contracts/machine/settings";
import type { ExecutionMode } from "@ai-sidekicks/contracts/repo/mount";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { modelNameFor } from "#renderer/lib/provider-binding/driver-catalog.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { MachineSettingRow } from "../../components/MachineSettingRow.js";
import { MachineSettingSwitchRow } from "../../components/MachineSettingSwitchRow.js";
import {
  PreferenceChoiceRow,
  type PreferenceChoiceOption,
} from "../../components/PreferenceChoiceRow.js";
import { SettingsFact } from "../../components/SettingsFact.js";
import { useMachineSettings } from "../../machine/hooks/useMachineSettings.js";
import { useSettingsFileLoadingDelay } from "../../machine/hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "../../types.js";
import { CommitTextModelRow } from "./commit-text/CommitTextModelRow.js";
import { descriptionLinesOf, GENERAL_CONTROLS, keepAwakeControlOn } from "./controls.js";
import { EditorChoiceRow } from "./editor/EditorChoiceRow.js";
import { useProviderModelList, type ProviderModelList } from "./hooks/useProviderModelList.js";
import { UpdatesBlock } from "./updates/UpdatesBlock.js";

/**
 * The General page: the running version, platform, architecture and locale, the update block and
 * the crash-report switch, then the machine's preferences for new sessions, opening files and the
 * text Generate writes.
 */
export function GeneralPage(props: { readonly context: SettingsPageContext }): ReactNode {
  const { bridge, updateReading } = props.context;
  const { app } = bridge;
  const preferences = useMachineSettings(bridge);
  const clock = useClock();
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  const modelList = useProviderModelList(bridge, clock);
  const { settings } = preferences;
  const keepAwakeControl = keepAwakeControlOn(app.platform);
  return (
    <div className="meridian-settings-page">
      <dl className="meridian-settings-page__facts">
        <SettingsFact control={GENERAL_CONTROLS.version}>
          <WireFigure value={app.version} />
        </SettingsFact>
        <SettingsFact control={GENERAL_CONTROLS.platform}>
          <WireFigure value={app.platform} />
        </SettingsFact>
        <SettingsFact control={GENERAL_CONTROLS.architecture}>
          <WireFigure value={app.arch} />
        </SettingsFact>
        <SettingsFact control={GENERAL_CONTROLS.language}>
          <WireFigure value={app.locale} />
        </SettingsFact>
      </dl>
      <UpdatesBlock
        reading={updateReading.reading}
        onReadAgain={updateReading.readAgain}
        runningVersion={app.version}
        updater={bridge.update}
        preferences={preferences}
        isPastLoadingDelay={isPastLoadingDelay}
      />
      <section className="meridian-settings-page__block">
        <MachineSettingSwitchRow
          preferences={preferences}
          member="keepCrashReports"
          control={GENERAL_CONTROLS.keepCrashReports}
          descriptionLines={descriptionLinesOf(GENERAL_CONTROLS.keepCrashReports)}
          isPastLoadingDelay={isPastLoadingDelay}
        />
      </section>
      <section className="meridian-settings-page__block">
        <MachineSettingSwitchRow
          preferences={preferences}
          member="newSessionCarriesLastModel"
          control={GENERAL_CONTROLS.startOnLastModel}
          descriptionLines={lastUsedLines(settings.lastLeadModel, modelList)}
          isPastLoadingDelay={isPastLoadingDelay}
        />
        <MachineSettingSwitchRow
          preferences={preferences}
          member="keepAwakeWhileAgentWorks"
          control={keepAwakeControl}
          descriptionLines={descriptionLinesOf(keepAwakeControl)}
          isPastLoadingDelay={isPastLoadingDelay}
        />
        <EditorChoiceRow
          bridge={bridge}
          preferences={preferences}
          clock={clock}
          isPastLoadingDelay={isPastLoadingDelay}
        />
        <CommitTextModelRow
          preferences={preferences}
          modelList={modelList}
          isPastLoadingDelay={isPastLoadingDelay}
        />
        <MachineSettingRow
          preferences={preferences}
          member="defaultCheckout"
          control={GENERAL_CONTROLS.defaultCheckout}
          descriptionLines={descriptionLinesOf(GENERAL_CONTROLS.defaultCheckout)}
          isPastLoadingDelay={isPastLoadingDelay}
          renderControlRow={() => (
            <PreferenceChoiceRow
              control={GENERAL_CONTROLS.defaultCheckout}
              descriptionLines={descriptionLinesOf(GENERAL_CONTROLS.defaultCheckout)}
              options={CHECKOUT_ORDER.map((mode) => CHECKOUT_OPTIONS[mode])}
              value={settings.defaultCheckout}
              defaultOption={CHECKOUT_OPTIONS[MACHINE_SETTINGS_DEFAULTS.defaultCheckout]}
              isPending={preferences.isPending("defaultCheckout")}
              onChoose={(value) => {
                const mode = CHECKOUT_ORDER.find((candidate) => candidate === value);
                if (mode !== undefined) {
                  preferences.choose("defaultCheckout", mode);
                }
              }}
            />
          )}
        />
      </section>
    </div>
  );
}

/** The two places a new project session can start, in the order the choice lists them. */
const CHECKOUT_ORDER: readonly ExecutionMode[] = ["provisionedWorktree", "boundRoot"];

/** Each place's entry in the choice. */
const CHECKOUT_OPTIONS: Readonly<Record<ExecutionMode, PreferenceChoiceOption>> = {
  provisionedWorktree: { value: "provisionedWorktree", label: "A new worktree" },
  boundRoot: { value: "boundRoot", label: "The checkout the project already has" },
};

/**
 * What a new session would carry: the model by the name the newest read lists it under, or by its
 * id where that read left it out, and the effort as the wire sent it, `auto` at the provider's
 * default. No line before the first model was picked or before the first read has come back.
 */
function lastUsedLines(
  lastLeadModel: LastLeadModel | null,
  modelList: ProviderModelList,
): readonly string[] {
  if (lastLeadModel === null || !modelList.hasSettled) {
    return [];
  }
  const modelName =
    modelNameFor(modelList.reading, lastLeadModel.providerName, lastLeadModel.modelId) ??
    lastLeadModel.modelId;
  return [`Last used: ${modelName}, at ${lastLeadModel.effort ?? "auto"} effort`];
}
