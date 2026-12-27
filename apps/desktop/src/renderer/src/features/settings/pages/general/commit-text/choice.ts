import type { CommitTextModel } from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import type {
  PreferenceChoiceEntry,
  PreferenceChoiceOption,
} from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import {
  modelKeyOf,
  modelLabel,
  nativeModelId,
} from "#renderer/lib/provider-binding/driver-catalog.js";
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
  const value =
    chosen === null
      ? AUTOMATIC_OPTION.value
      : modelKeyOf(
          chosen.provider,
          modelList.selectedPickerId ?? chosen.modelId,
          chosen.largerWindow,
        );
  const entries: PreferenceChoiceEntry[] = [AUTOMATIC_OPTION];
  for (const report of modelList.reading?.models.providers ?? []) {
    if (!report.models?.length) {
      continue;
    }
    const provider = report.providerName;
    const options = report.models.map((model) => {
      const optionValue = modelKeyOf(provider, model.id, model.largerWindow);
      choiceByValue.set(optionValue, {
        provider,
        modelId: nativeModelId(model),
        largerWindow: model.largerWindow,
      });
      return { value: optionValue, label: modelLabel(model) };
    });
    entries.push({ label: providerNameOf(provider), options });
  }
  if (chosen !== null && !choiceByValue.has(value)) {
    choiceByValue.set(value, chosen);
    entries.push({ value, label: modelList.heldLabel ?? chosen.modelId });
  }
  return { entries, value, choiceByValue };
}
