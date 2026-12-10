// What `Commit and pull request text` offers when one provider's models were read and another's
// could not be: the failed provider is left out with nothing in its place, and a model already
// chosen on it stays the choice, drawn by the name an earlier read gave it or else by its id.
import { describe, expect, it } from "vitest";

import type { CommitTextModel } from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import type { PreferenceChoiceEntry } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import type { DriverCatalogReading } from "#renderer/lib/provider-binding/driver-catalog.js";
import type { ProviderModelList } from "../hooks/useProviderModelList.js";
import { AUTOMATIC_OPTION, commitTextModelChoiceOf, type CommitTextModelChoice } from "./choice.js";

const LISTED_PROVIDER = "listed-provider" as ProviderId;
const FAILED_PROVIDER = "failed-provider" as ProviderId;

const READING: DriverCatalogReading = {
  models: {
    providers: [
      {
        providerName: LISTED_PROVIDER,
        models: [modelRow("opus", "Claude Opus 5"), modelRow("sonnet", "Claude Sonnet 5")],
      },
      { providerName: FAILED_PROVIDER, failure: { code: "provider.notSignedIn" } },
    ],
  },
};

describe("the commit text choice — a provider whose models could not be read is left out", () => {
  it("lists Automatic and the read provider's models, and keeps a model held on the other", () => {
    const unchosen = choiceOver(null, () => undefined);
    expect(labelsOf(unchosen.entries)).toEqual([
      "Automatic",
      ["Claude Code", ["Claude Opus 5", "Claude Sonnet 5"]],
    ]);
    expect(unchosen.value).toBe(AUTOMATIC_OPTION.value);

    const held: CommitTextModel = { provider: FAILED_PROVIDER, modelId: "gpt-6" };
    const byId = choiceOver(held, () => undefined);
    expect(labelsOf(byId.entries)).toEqual([
      "Automatic",
      ["Claude Code", ["Claude Opus 5", "Claude Sonnet 5"]],
      "gpt-6",
    ]);
    expect(byId.entries.at(-1)).not.toHaveProperty("isHidden", true);
    expect(byId.choiceByValue.get(byId.value)).toEqual(held);

    const byName = choiceOver(held, (provider, modelId) =>
      provider === FAILED_PROVIDER && modelId === "gpt-6" ? "GPT-6" : undefined,
    );
    expect(labelsOf(byName.entries).at(-1)).toBe("GPT-6");
    expect(byName.choiceByValue.get(byName.value)).toEqual(held);
  });
});

function choiceOver(
  chosen: CommitTextModel | null,
  modelNameReadBefore: ProviderModelList["modelNameReadBefore"],
): CommitTextModelChoice {
  return commitTextModelChoiceOf(
    { reading: READING, hasSettled: true, modelNameReadBefore },
    chosen,
    (provider) => (provider === LISTED_PROVIDER ? "Claude Code" : "Codex"),
  );
}

// Each entry's words, a group as its label beside its options' labels.
function labelsOf(
  entries: readonly PreferenceChoiceEntry[],
): readonly (string | readonly [string, readonly string[]])[] {
  return entries.map((entry) =>
    "options" in entry
      ? ([entry.label, entry.options.map((option) => option.label)] as const)
      : entry.label,
  );
}

function modelRow(id: string, name: string): ProviderModel {
  return { id, name, capabilities: [], fast: false, largerWindow: false, isDefault: false };
}
