import type {
  PluginCatalogEntry,
  PluginSection,
  PluginSummary,
} from "@ai-sidekicks/contracts/plugin";

import { formatCount } from "#renderer/lib/wire/figures.js";

/** A catalog entry or a plugin the terminal still has after it left the catalog. */
export interface ListedPlugin extends PluginSummary {
  readonly section: PluginSection;
  readonly carries?: PluginCatalogEntry["carries"];
}

/** Match by the provider's id. Installed state is authoritative even after the catalog was read. */
export function listedPlugins(
  catalog: readonly PluginCatalogEntry[],
  installed: readonly PluginSummary[] | undefined,
  changes: ReadonlyMap<string, PluginSummary | undefined>,
): readonly ListedPlugin[] {
  const inventory = installed ?? catalog.filter((plugin) => plugin.installed);
  const remaining = new Map<string, PluginSummary>(inventory.map((entry) => [entry.id, entry]));
  for (const [id, plugin] of changes) {
    if (plugin) remaining.set(id, plugin);
    else remaining.delete(id);
  }
  const rows: ListedPlugin[] = catalog.map((entry) => {
    const current = remaining.get(entry.id);
    if (current) {
      remaining.delete(entry.id);
      return { ...entry, ...current, description: current.description || entry.description };
    }
    const { loadError: _error, ...available } = entry;
    return { ...available, installed: false };
  });
  for (const plugin of remaining.values()) rows.push({ ...plugin, section: "catalog" });
  return rows;
}

/** The counts a row carries even while closed. A provider may supply none. */
export function carriedCounts({ carries }: ListedPlugin): string {
  if (!carries) return "";
  return [
    quantity(carries.agents, "sidekick"),
    quantity(carries.skills, "skill"),
    quantity(carries.mcpServers, "tool server"),
    quantity(carries.hooks, "hook"),
  ]
    .filter(Boolean)
    .join(" · ");
}

function quantity(count: number, name: string): string {
  return count === 0 ? "" : `${formatCount(count)} ${name}${count === 1 ? "" : "s"}`;
}
