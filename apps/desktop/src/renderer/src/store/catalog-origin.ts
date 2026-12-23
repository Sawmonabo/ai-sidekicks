import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type { Place } from "@ai-sidekicks/contracts/place";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";
import { providerNameOf } from "./providers/name.js";

/** The origin words for an agent or skill, including its plugin or provider. */
export function catalogOrigin(
  entry: Pick<SkillListEntry, "origin" | "scope" | "place"> & {
    readonly originProvider?: SkillListEntry["originProvider"];
    readonly pluginName?: string | undefined;
  },
  sections: readonly ProviderSection[],
): string {
  const where = entry.place === undefined ? "" : " · " + entry.place.distro;
  if (entry.origin === "plugin") {
    return `plugin · ${entry.pluginName ?? ""}${where}`;
  }
  const source =
    entry.originProvider === undefined
      ? "sidekicks"
      : providerNameOf(sections, entry.originProvider).toLowerCase();
  return `${source} · ${entry.scope}${where}`;
}

/** Personal Sidekicks files are shared. Provider and project files belong to one place. */
export function isAvailableInPlace(
  entry: Pick<SkillListEntry, "origin" | "scope" | "place">,
  place: Place | undefined,
): boolean {
  return (
    (entry.origin === "ours" && entry.scope === "global") ||
    entry.place?.distro === (typeof place === "object" ? place.distro : undefined)
  );
}

/** Agents follow their own provider across the bridge. Skills follow the session's provider. */
export function isDisabledInProject(
  entry: AgentDefinitionListEntry | SkillListEntry,
  projectId: string | undefined,
  provider: SkillListEntry["originProvider"] = entry.originProvider,
): boolean {
  const exception = entry.projectVisibility?.find(
    (choice) => choice.projectId === projectId && choice.provider === provider,
  );
  return (
    exception?.disabled ??
    (typeof entry.disabledInProvider === "boolean"
      ? entry.disabledInProvider
      : provider !== undefined && entry.disabledInProvider.includes(provider))
  );
}
