import type {
  PluginCatalogEntry,
  PluginSection,
  PluginSummary,
} from "@ai-sidekicks/contracts/plugin";

import { quantity } from "#renderer/lib/wire/figures.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** A successful removal has no row. A refused change still warrants a fresh installed list. */
export type PluginChangeReply = DaemonReply<PluginSummary | undefined>;

/** The catalog keeps a plugin busy even when a search hides its question. */
export interface PluginSubmission {
  readonly pending: boolean;
  readonly checking: boolean;
  /** True only when this press was admitted and the provider confirmed the change. */
  readonly submit: (send: () => Promise<PluginChangeReply>) => Promise<boolean>;
}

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
  const rows = new Map<string, ListedPlugin>();
  for (const entry of catalog) {
    if (rows.has(entry.id)) continue;
    const current = remaining.get(entry.id);
    if (current) {
      remaining.delete(entry.id);
      rows.set(entry.id, {
        ...current,
        section: entry.section,
        carries: entry.carries,
        description: current.description || entry.description,
      });
    } else if (!entry.installed) {
      rows.set(entry.id, entry);
    } else {
      const { loadError: _error, ...available } = entry;
      rows.set(entry.id, { ...available, installed: false });
    }
  }
  for (const plugin of remaining.values()) rows.set(plugin.id, { ...plugin, section: "catalog" });
  return [...rows.values()];
}

/** The counts a row carries even while closed. A provider may supply none. */
export function carriedCounts({ carries }: ListedPlugin): string {
  if (!carries) return "";
  return [
    carries.agents && quantity(carries.agents, "sidekick"),
    carries.skills && quantity(carries.skills, "skill"),
    carries.mcpServers && quantity(carries.mcpServers, "tool server"),
    carries.hooks && quantity(carries.hooks, "hook"),
  ]
    .filter(Boolean)
    .join(" · ");
}
