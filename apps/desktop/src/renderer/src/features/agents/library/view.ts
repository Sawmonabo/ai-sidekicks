import {
  INHERIT_MODEL,
  type AgentDefinitionListEntry,
  type AgentDefinitionId,
} from "@ai-sidekicks/contracts/agent/definition";
import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { placedPath } from "#renderer/lib/place.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { toolLabels } from "#renderer/lib/tool-labels.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { catalogOrigin } from "#renderer/store/catalog-origin.js";

/** The provider that can supply a model omitted from its own role file. */
export function nativeProviderOf(
  entry: AgentDefinitionListEntry | undefined,
): ProviderId | undefined {
  return entry?.origin === "plugin" ? entry.bindings.default.providerName : entry?.originProvider;
}

/** A native file may omit the model. Only that provider can supply its default at launch. */
export function explicitModelOf(
  entry: AgentDefinitionListEntry,
  binding: AgentDefinitionListEntry["bindings"]["default"],
): string | undefined {
  return binding.providerName !== undefined &&
    binding.providerName === nativeProviderOf(entry) &&
    binding.modelId === INHERIT_MODEL
    ? undefined
    : binding.modelId;
}

/** Index each spelling once per catalog reading. The same text can name an unrelated server
 * in a definition whose provider uses a different selector grammar. */
export function callbackSearchLabels(tools: readonly CallbackToolEntry[]): CallbackSearchLabels {
  const portable = toolLabels(tools);
  const native = new Map<string, Map<string, string>>();
  for (const tool of tools) {
    const label = portable.get(tool.name);
    if (label === undefined || tool.nativeSelectors === undefined) continue;
    for (const [provider, selector] of Object.entries(tool.nativeSelectors)) {
      if (selector === undefined) continue;
      const labels = native.get(provider) ?? new Map<string, string>();
      labels.set(selector, label);
      native.set(provider, labels);
    }
  }
  return { portable, native };
}

/** Search the names shown on a card as well as every configured model and tool. */
export function matchesDefinition(
  entry: AgentDefinitionListEntry,
  query: string,
  providers: readonly ProviderSection[],
  callbackLabels: CallbackSearchLabels,
): boolean {
  const needle = foldName(query.trim());
  if (!needle) return true;
  const bindings = [entry.bindings.default, ...entry.bindings.overrides];
  const labels = bindings.map((binding) =>
    entry.nativeToolProvider !== undefined && entry.nativeToolProvider === binding.providerName
      ? callbackLabels.native.get(entry.nativeToolProvider)
      : callbackLabels.portable,
  );
  return [
    entry.name,
    entry.description,
    entry.place === undefined
      ? lastPathSegment(entry.sourcePath)
      : entry.sourcePath.slice(entry.sourcePath.lastIndexOf("/") + 1),
    catalogOrigin(entry, providers),
    ...(entry.toolAllowlist ?? []).flatMap((name) => [
      name,
      ...labels.map((index) => index?.get(name) ?? ""),
      ...providers.flatMap((provider) =>
        provider.builtInTools.filter((tool) => tool.name === name).map((tool) => tool.label),
      ),
    ]),
    ...bindings.flatMap((binding) => [
      binding.providerName === undefined
        ? binding.unsupportedProviderName
        : providerNameOf(providers, binding.providerName),
      explicitModelOf(entry, binding) ?? "Default",
    ]),
  ].some((word) => foldName(word).includes(needle));
}

/** The source path is display text only, including its distribution when it has one. */
export function definitionPath(entry: AgentDefinitionListEntry): string {
  return placedPath(entry.sourcePath, entry.place);
}

/** Shift adds the visible range from the last tick, in the current display order. */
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

interface CallbackSearchLabels {
  readonly portable: ReadonlyMap<string, string>;
  readonly native: ReadonlyMap<string, ReadonlyMap<string, string>>;
}
