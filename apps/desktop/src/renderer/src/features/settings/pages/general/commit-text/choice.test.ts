import { describe, expect, it } from "vitest";

import type { CommitTextModel } from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import type { PreferenceChoiceEntry } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import type { DriverCatalogReading } from "#renderer/lib/provider-binding/driver-catalog.js";
import { AUTOMATIC_OPTION, commitTextModelChoiceOf, type CommitTextModelChoice } from "./choice.js";

const LISTED_PROVIDER = "listed-provider" as ProviderId;
const FAILED_PROVIDER = "failed-provider" as ProviderId;

describe("the commit text choice", () => {
  it("leaves a failed provider out while keeping its saved choice visible", () => {
    const reading = catalog([
      modelRow("opus", "Claude Opus 5"),
      modelRow("sonnet", "Claude Sonnet 5"),
    ]);
    const unchosen = choiceOver(reading, null);
    expect(labelsOf(unchosen.entries)).toEqual([
      "Automatic",
      ["Claude Code", ["Claude Opus 5", "Claude Sonnet 5"]],
    ]);
    expect(unchosen.value).toBe(AUTOMATIC_OPTION.value);
    expect(unchosen.choiceByValue.get(unchosen.value)).toBeNull();

    const held: CommitTextModel = {
      provider: FAILED_PROVIDER,
      modelId: "gpt-6",
      largerWindow: true,
    };
    const initial = choiceOver(undefined, held);
    expect(labelsOf(initial.entries)).toEqual(["Automatic", "gpt-6"]);
    expect(initial.entries.at(-1)).not.toHaveProperty("isHidden", true);
    const byId = choiceOver(reading, held);
    expect(labelsOf(byId.entries)).toEqual([
      "Automatic",
      ["Claude Code", ["Claude Opus 5", "Claude Sonnet 5"]],
      "gpt-6",
    ]);
    expect(byId.choiceByValue.get(byId.value)).toEqual(held);

    const byName = choiceOver(reading, held, "GPT-6");
    expect(labelsOf(byName.entries).at(-1)).toBe("GPT-6");
    expect(byName.choiceByValue.get(byName.value)).toEqual(held);
  });

  it("keeps either window selected across reordering, absence and recovery", () => {
    const base = { ...modelRow("paired", "Paired"), contextWindow: 272_000 };
    const large = { ...base, contextWindow: 872_000, largerWindow: true };
    const listed = catalog([base, large]);
    const initial = choiceOver(listed, null);
    expect(labelsOf(initial.entries)).toEqual([
      "Automatic",
      ["Claude Code", ["Paired · 272K", "Paired · 872K"]],
    ]);
    for (const [selected, sibling, label] of [
      [base, large, "Paired · 272K"],
      [large, base, "Paired · 872K"],
    ] as const) {
      const pick = {
        provider: LISTED_PROVIDER,
        modelId: selected.id,
        largerWindow: selected.largerWindow,
      };
      const chosen = choiceOver(listed, pick);
      expect(initial.choiceByValue.get(chosen.value)).toEqual(pick);
      const reordered = choiceOver(catalog([large, base]), pick);
      expect(reordered.value).toBe(chosen.value);
      const missing = choiceOver(catalog([sibling]), pick, label);
      expect(labelsOf(missing.entries).at(-1)).toBe(label);
      expect(missing.choiceByValue.get(missing.value)).toEqual(pick);
      expect(choiceOver(listed, pick, label)).toEqual(chosen);
    }
  });
});

function catalog(models: ProviderModel[]): DriverCatalogReading {
  return {
    models: {
      providers: [
        { providerName: LISTED_PROVIDER, models },
        { providerName: FAILED_PROVIDER, failure: { code: "provider.notSignedIn" } },
      ],
    },
  };
}

function choiceOver(
  reading: DriverCatalogReading | undefined,
  chosen: CommitTextModel | null,
  heldLabel?: string,
): CommitTextModelChoice {
  return commitTextModelChoiceOf(
    { reading, hasSettled: reading !== undefined, heldLabel },
    chosen,
    (provider) => (provider === LISTED_PROVIDER ? "Claude Code" : "Codex"),
  );
}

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
