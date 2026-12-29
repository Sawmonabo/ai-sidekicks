import "./GeneralPage.css";

import type { ReactNode } from "react";

import {
  MACHINE_SETTINGS_DEFAULTS,
  type LastLeadModel,
} from "@ai-sidekicks/contracts/machine/settings";
import type { ExecutionMode } from "@ai-sidekicks/contracts/repo/mount";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { modelForBinding } from "#renderer/lib/provider-binding/driver-catalog.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { MachineSettingRow } from "../../components/MachineSettingRow.js";
import { MachineSettingSwitchRow } from "../../components/MachineSettingSwitchRow.js";
import {
  PreferenceChoiceRow,
  type PreferenceChoiceOption,
} from "../../components/PreferenceChoiceRow.js";
import { SettingsFact } from "../../components/SettingsFact.js";
import {
  type MachineSettingsBinding,
  useMachineSettings,
} from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "../../types.js";
import { CommitTextModelRow } from "./commit-text/CommitTextModelRow.js";
import {
  crashReportsControl,
  descriptionLinesOf,
  GENERAL_CONTROLS,
  keepAwakeControlOn,
} from "./controls.js";
import { EditorChoiceRow } from "./editor/EditorChoiceRow.js";
import { useProviderModelList, type ProviderModelList } from "./hooks/useProviderModelList.js";
import { UpdatesBlock } from "./updates/UpdatesBlock.js";

/**
 * The General page: the running version, platform, architecture and locale, the update block and
 * the crash-report switch, then the machine's preferences for new sessions, opening files and the
 * text Generate writes.
 */
export function GeneralPage(props: { readonly context: SettingsPageContext }): ReactNode {
  const { bridge } = props.context;
  const preferences = useMachineSettings(bridge);
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const machine = { preferences, isPastLoadingDelay };
  return bridge.desktop && bridge.remote ? (
    <Visiting context={props.context} machine={machine} device={bridge.desktop.local} />
  ) : (
    <GeneralContent context={props.context} machine={machine} install={machine} />
  );
}

interface SettingRows {
  readonly preferences: MachineSettingsBinding;
  readonly isPastLoadingDelay: boolean;
}

/** A remote desktop needs both services. A browser already holds its own device choices. */
function Visiting(props: {
  readonly context: SettingsPageContext;
  readonly machine: SettingRows;
  readonly device: SettingsPageContext["bridge"];
}): ReactNode {
  const preferences = useMachineSettings(props.device);
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  return (
    <GeneralContent
      context={props.context}
      machine={props.machine}
      install={{ preferences, isPastLoadingDelay }}
    />
  );
}

function GeneralContent({
  context,
  machine,
  install,
}: {
  readonly context: SettingsPageContext;
  readonly machine: SettingRows;
  readonly install: SettingRows;
}): ReactNode {
  const { bridge, updateReading } = context;
  const { app, update } = bridge.desktop?.local ?? bridge;
  const { preferences, isPastLoadingDelay } = machine;
  const clock = useClock();
  const { settings } = preferences;
  const modelList = useProviderModelList(bridge, clock, settings.commitTextModel);
  const keepAwakeControl = keepAwakeControlOn(bridge);
  const crashReports = crashReportsControl(bridge);
  return (
    <div className="meridian-settings-page">
      <dl className="meridian-settings-page__facts meridian-settings-page__facts--install">
        <SettingsFact control={GENERAL_CONTROLS.version}>
          <WireFigure value={app.version} />
        </SettingsFact>
        <SettingsFact control={GENERAL_CONTROLS.platform}>
          <WireFigure value={app.platform} />
        </SettingsFact>
        {app.arch !== undefined && (
          <SettingsFact control={GENERAL_CONTROLS.architecture}>
            <WireFigure value={app.arch} />
          </SettingsFact>
        )}
        <SettingsFact control={GENERAL_CONTROLS.language}>
          <WireFigure value={app.locale} />
        </SettingsFact>
      </dl>
      {update && updateReading ? (
        <UpdatesBlock
          navigation={
            bridge.desktop && bridge.remote
              ? {
                  navigate(route) {
                    const id = bridge.desktop?.directory.snapshot().localId;
                    if (id) bridge.machines?.openOn(id, route);
                  },
                }
              : context.navigation
          }
          reading={updateReading.reading}
          onReadAgain={updateReading.readAgain}
          runningVersion={app.version}
          updater={update}
          install={install}
          preferences={preferences}
          isPastLoadingDelay={isPastLoadingDelay}
        />
      ) : (
        <UpdatesBlock preferences={preferences} isPastLoadingDelay={isPastLoadingDelay} />
      )}
      <section className="meridian-settings-page__block">
        <MachineSettingSwitchRow
          preferences={install.preferences}
          member="keepCrashReports"
          control={crashReports}
          descriptionLines={descriptionLinesOf(crashReports)}
          isPastLoadingDelay={install.isPastLoadingDelay}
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
 * default. Once a model has been picked, reserve its line while looking up the label.
 */
function lastUsedLines(
  lastLeadModel: LastLeadModel | null,
  modelList: ProviderModelList,
): readonly ReactNode[] {
  if (lastLeadModel === null) {
    return [];
  }
  const modelName =
    modelForBinding(
      modelList.reading,
      lastLeadModel.providerName,
      lastLeadModel.modelId,
      lastLeadModel.largerWindow,
    )?.name ?? lastLeadModel.modelId;
  return [
    <span
      key="last-model"
      className="meridian-settings-last-model"
      aria-hidden={!modelList.hasSettled}
    >
      <span>
        {modelList.hasSettled &&
          `Last used: ${modelName}, at ${lastLeadModel.effort ?? "auto"} effort`}
      </span>
    </span>,
  ];
}
