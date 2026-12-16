import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";
import { providerNameOf } from "./providers/name.js";

/** The origin words for an agent or skill, including its plugin or provider. */
export function catalogOrigin(
  entry: Pick<SkillListEntry, "origin" | "scope"> & {
    readonly originProvider?: SkillListEntry["originProvider"];
    readonly pluginName?: string | undefined;
  },
  sections: readonly ProviderSection[],
): string {
  if (entry.origin === "plugin") {
    return `plugin · ${entry.pluginName ?? ""}`;
  }
  const source =
    entry.originProvider === undefined
      ? "sidekicks"
      : providerNameOf(sections, entry.originProvider).toLowerCase();
  return `${source} · ${entry.scope}`;
}
