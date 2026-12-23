import type {
  PluginCatalogEntry,
  PluginSection,
  PluginSummary,
} from "@ai-sidekicks/contracts/plugin";

import { quantity } from "#renderer/lib/wire/figures.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** A successful removal has no row. A refused change still warrants a fresh installed list. */
export type PluginChangeReply = DaemonReply<PluginSummary | undefined>;

/** The catalog keeps a plugin busy even when a search hides its question. */
export interface PluginSubmission {
  readonly pending: boolean;
  readonly checking: boolean;
  readonly refusal: ExtendedRefusal | undefined;
  /** Report failures at the form until it closes or its page leaves the window. */
  readonly registerQuestion: (id: string) => () => void;
  /** True only when this press was admitted and the provider confirmed the change. */
  readonly submit: (send: () => Promise<PluginChangeReply>) => Promise<boolean>;
}

/** A catalog entry or a plugin the terminal still has after it left the catalog. */
export interface ListedPlugin extends PluginSummary {
  readonly section: PluginSection;
  readonly carries?: PluginCatalogEntry["carries"];
}

/** A terminal refresh wins over installation flags in older catalog pages. */
export function listedPlugin(
  entry: PluginCatalogEntry,
  installed: ReadonlyMap<string, PluginSummary> | undefined,
): ListedPlugin {
  if (!installed) return entry;
  const current = installed.get(entry.id);
  if (current)
    return {
      ...current,
      section: entry.section,
      carries: entry.carries,
      description: current.description || entry.description,
    };
  if (!entry.installed) return entry;
  const { loadError: _error, ...available } = entry;
  return { ...available, installed: false };
}

/** The counts a row carries even while closed. A provider may supply none. */
export function carriedCounts(carries: ListedPlugin["carries"]): string {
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
