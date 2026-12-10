// The choice of `Commit and pull request text`: `Automatic`, then each provider whose models were
// read, under its name, with every model it lists by the model's own name in the provider's order.
// The setting keeps a model, not a window, so each model id is listed once, under its first row's
// name. A provider whose models could not be read has no group. A chosen model the list does not
// hold stands alone after the groups, by the name a read of this mount gave it or else by its id,
// and blank until the first read has come back.

import type { CommitTextModel } from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import type {
  PreferenceChoiceEntry,
  PreferenceChoiceOption,
} from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import type { ProviderModelList } from "../hooks/useProviderModelList.js";

/** `Automatic`, the first entry, which `null` stands for. */
export const AUTOMATIC_OPTION: PreferenceChoiceOption = { value: "", label: "Automatic" };

/** The choice's entries, the entry the saved choice stands on, and what each entry writes. */
export interface CommitTextModelChoice {
  readonly entries: readonly PreferenceChoiceEntry[];
  readonly value: string;
  /** What picking an entry writes, by the entry's value: a model, or `null` for `Automatic`. */
  readonly choiceByValue: ReadonlyMap<string, CommitTextModel | null>;
}

/**
 * The choice over `modelList` with `chosen` held, `providerNameOf` naming a provider as the
 * provider list does.
 */
export function commitTextModelChoiceOf(
  modelList: ProviderModelList,
  chosen: CommitTextModel | null,
  providerNameOf: (provider: ProviderId) => string,
): CommitTextModelChoice {
  const choiceByValue = new Map<string, CommitTextModel | null>([[AUTOMATIC_OPTION.value, null]]);
  let value = chosen === null ? AUTOMATIC_OPTION.value : undefined;
  const entries: PreferenceChoiceEntry[] = [AUTOMATIC_OPTION];
  for (const report of modelList.reading?.models.providers ?? []) {
    if (report.models === undefined) {
      continue;
    }
    const options: PreferenceChoiceOption[] = [];
    const modelIdsListed = new Set<string>();
    for (const model of report.models) {
      if (modelIdsListed.has(model.id)) {
        continue;
      }
      modelIdsListed.add(model.id);
      const optionValue = `model:${choiceByValue.size}`;
      choiceByValue.set(optionValue, { provider: report.providerName, modelId: model.id });
      options.push({ value: optionValue, label: model.name });
      if (chosen?.provider === report.providerName && chosen.modelId === model.id) {
        value = optionValue;
      }
    }
    entries.push({ label: providerNameOf(report.providerName), options });
  }
  if (chosen === null || value !== undefined) {
    return { entries, value: value ?? AUTOMATIC_OPTION.value, choiceByValue };
  }
  choiceByValue.set(HELD_CHOICE_VALUE, chosen);
  entries.push(
    modelList.hasSettled
      ? {
          value: HELD_CHOICE_VALUE,
          label: modelList.modelNameReadBefore(chosen.provider, chosen.modelId) ?? chosen.modelId,
        }
      : { value: HELD_CHOICE_VALUE, label: "", isHidden: true },
  );
  return { entries, value: HELD_CHOICE_VALUE, choiceByValue };
}

/** The value of the entry a chosen model the list does not hold stands on. */
const HELD_CHOICE_VALUE = "held";
