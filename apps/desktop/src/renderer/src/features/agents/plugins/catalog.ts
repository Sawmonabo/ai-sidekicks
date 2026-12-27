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
  readonly position: number;
  /** Keep an open question in its page, including offscreen. */
  readonly registerQuestion: (id: string, position: number) => () => void;
  /** True only when this press was admitted and the provider confirmed the change. */
  readonly submit: (send: () => Promise<PluginChangeReply>) => Promise<boolean>;
}

/** A catalog entry or a plugin the terminal still has after it left the catalog. */
export interface ListedPlugin extends PluginSummary {
  readonly section: PluginSection;
  readonly carries?: PluginCatalogEntry["carries"];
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
