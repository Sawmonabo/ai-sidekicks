import type {
  AgentDefinitionListEntry,
  AgentDefinitionId,
} from "@ai-sidekicks/contracts/agent/definition";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { callbackToolLabel } from "#renderer/lib/callback-tool-label.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { catalogOrigin } from "#renderer/store/catalog-origin.js";

/** Search the names shown on a card as well as every configured model and tool. */
export function matchesDefinition(
  entry: AgentDefinitionListEntry,
  query: string,
  providers: readonly ProviderSection[],
): boolean {
  const needle = query.trim().toLocaleLowerCase();
  if (!needle) return true;
  return [
    entry.name,
    entry.description,
    catalogOrigin(entry, providers),
    ...(entry.toolAllowlist ?? []).flatMap((name) => [
      name,
      callbackToolLabel(name),
      ...providers.flatMap((provider) =>
        provider.builtInTools.filter((tool) => tool.name === name).map((tool) => tool.label),
      ),
    ]),
    ...[entry.bindings.default, ...entry.bindings.overrides].flatMap((binding) => [
      binding.providerName === undefined
        ? binding.unsupportedProviderName
        : providerNameOf(providers, binding.providerName),
      binding.modelId,
    ]),
  ].some((word) => word.toLocaleLowerCase().includes(needle));
}

/** The source path is display text only, including its distribution when it has one. */
export function definitionPath(entry: AgentDefinitionListEntry): string {
  return entry.place === undefined
    ? entry.sourcePath
    : `${entry.place.distro} · ${entry.sourcePath}`;
}

/** A shift press follows the visible ordering; hidden selections survive a narrower search. */
export function toggleSelection(
  rows: readonly AgentDefinitionListEntry[],
  id: AgentDefinitionId,
  current: ReadonlySet<AgentDefinitionId>,
  anchor: AgentDefinitionId | undefined,
): Set<AgentDefinitionId> {
  const next = new Set(current);
  const start = rows.findIndex((row) => row.definitionId === anchor);
  if (start < 0) {
    if (!next.delete(id)) next.add(id);
  } else {
    const end = rows.findIndex((row) => row.definitionId === id);
    for (const row of rows.slice(Math.min(start, end), Math.max(start, end) + 1))
      next.add(row.definitionId);
  }
  return next;
}
