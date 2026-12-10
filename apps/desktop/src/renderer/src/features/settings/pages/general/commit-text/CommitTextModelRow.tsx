// `Commit and pull request text`: the model Generate writes with, kept in the machine's settings
// file. The row stands with its label from the first frame, as every settings-file control's does,
// and once the file is read it is one choice over the page's one read of the providers' models.
// `Automatic` is always there; a provider whose models are not read yet or could not be read is
// left out with no line while the app reads them again by itself, and a chosen model stays chosen.
// The row's one line is the control's hint.

import type { ReactNode } from "react";

import { MachineSettingRow } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import type { MachineSettingsBinding } from "#renderer/features/settings/machine/hooks/useMachineSettings.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { descriptionLinesOf, GENERAL_CONTROLS } from "../controls.js";
import type { ProviderModelList } from "../hooks/useProviderModelList.js";
import { AUTOMATIC_OPTION, commitTextModelChoiceOf } from "./choice.js";

/** What the commit text row is handed. */
export interface CommitTextModelRowProps {
  /** The machine settings the choice reads and writes. */
  readonly preferences: Pick<
    MachineSettingsBinding,
    "snapshot" | "settings" | "isPending" | "refusalFor" | "choose" | "retry" | "readAgain"
  >;
  /** The page's one read of the providers' models. */
  readonly modelList: ProviderModelList;
  /** Whether the page's one loading delay has run out while the settings file is unread. */
  readonly isPastLoadingDelay: boolean;
}

/** The commit text row: its label until the settings file is read, then the choice. */
export function CommitTextModelRow(props: CommitTextModelRowProps): ReactNode {
  return (
    <MachineSettingRow
      preferences={props.preferences}
      member="commitTextModel"
      control={GENERAL_CONTROLS.commitTextModel}
      descriptionLines={COMMIT_TEXT_MODEL_LINES}
      isPastLoadingDelay={props.isPastLoadingDelay}
      renderControlRow={() => <CommitTextModelSelect {...props} />}
    />
  );
}

/** The row's line under its label. */
const COMMIT_TEXT_MODEL_LINES = descriptionLinesOf(GENERAL_CONTROLS.commitTextModel);

// The choice, mounted once the settings file has been read.
function CommitTextModelSelect(props: CommitTextModelRowProps): ReactNode {
  const { preferences } = props;
  const sections = useProviderSections();
  const choice = commitTextModelChoiceOf(
    props.modelList,
    preferences.settings.commitTextModel,
    (provider) => providerNameOf(sections, provider),
  );
  return (
    <PreferenceChoiceRow
      control={GENERAL_CONTROLS.commitTextModel}
      descriptionLines={COMMIT_TEXT_MODEL_LINES}
      options={choice.entries}
      value={choice.value}
      defaultOption={AUTOMATIC_OPTION}
      isPending={preferences.isPending("commitTextModel")}
      onChoose={(value) => {
        const model = choice.choiceByValue.get(value);
        if (model !== undefined) {
          preferences.choose("commitTextModel", model);
        }
      }}
    />
  );
}
