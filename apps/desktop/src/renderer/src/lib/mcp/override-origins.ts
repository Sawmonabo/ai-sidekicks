import type {
  McpManagedLayer,
  McpOverrideOrigin,
  McpPolicyKeepOut,
  McpServerInventoryEntry,
} from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { MCP_MANAGED_LAYER_WORDS } from "./managed-layer-words.js";
import { isProjectRoot } from "./project-roots.js";

/** One marker per affected scope and one detail line per source the provider identified. */
export interface ServerPolicy {
  readonly markers: readonly string[];
  readonly sources: readonly string[];
}

/** The overrides among `origins` that a project or a settings file at a path makes. */
export function placedOrigins(
  origins: readonly McpOverrideOrigin[] | undefined,
): readonly McpPlacedOrigin[] {
  return (origins ?? []).filter((origin): origin is McpPlacedOrigin => !("managedLayer" in origin));
}

/** A project name where one is attached, otherwise the path and its distribution. */
export function originName(origin: McpPlacedOrigin, projects: readonly ProjectListEntry[]): string {
  return (
    projects.find((project) => isProjectRoot(project, origin))?.name ??
    (origin.place === undefined ? origin.path : `${origin.path} · ${origin.place.distro}`)
  );
}

/** A provider's explanation takes precedence over our name for its policy layer. */
export function policySource(origin: McpOverrideOrigin): string {
  return "managedLayer" in origin
    ? (origin.disabledReason ?? MCP_MANAGED_LAYER_WORDS[origin.managedLayer])
    : originName(origin, []);
}

/** Resolve the reach separately from the source so a policy file never looks like a project. */
export function serverPolicy(
  entry: McpServerInventoryEntry,
  projects: readonly ProjectListEntry[],
  accounts: readonly ListedProviderAccount[],
): ServerPolicy {
  const markers = new Set<string>();
  const sources = new Set<string>();
  const policies: McpPolicyKeepOut[] = [...entry.keptOutBy];
  for (const origin of entry.disabledIn ?? []) {
    if ("managedLayer" in origin) policies.push({ origin });
  }
  for (const { origin, providerAccountId, projectRoot } of policies) {
    const accountId =
      providerAccountId ??
      (origin && "managedLayer" in origin ? origin.providerAccountId : undefined);
    const account = accountId && accounts.find((held) => held.accountId === accountId);
    const project = projectRoot ? ` in ${originName(projectRoot, projects)}` : "";
    const accountWords = account ? ` · ${account.label}` : "";
    const hasOtherAccounts =
      account &&
      accounts.some(
        (held) => held.provider === entry.provider && held.accountId !== account.accountId,
      );
    markers.add(`Off by policy${project}${hasOtherAccounts ? accountWords : ""}`);
    if (origin) sources.add(`${policySource(origin)}${project}${accountWords}`);
  }
  return { markers: [...markers], sources: [...sources] };
}

type McpPlacedOrigin = Exclude<McpOverrideOrigin, McpManagedLayer>;
