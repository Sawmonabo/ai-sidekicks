// Where the overrides on a server are set, split by kind: a project or a settings file at a path,
// or a managed layer, a policy no file on the computer holds.

import type {
  McpManagedLayer,
  McpManagedLayerKind,
  McpOverrideOrigin,
} from "@ai-sidekicks/contracts/mcp/server";

/** An override a project or a settings file makes at its path; a managed layer names no path. */
export type McpPlacedOrigin = Exclude<McpOverrideOrigin, McpManagedLayer>;

/** The overrides among `origins` that a project or a settings file at a path makes. */
export function placedOrigins(
  origins: readonly McpOverrideOrigin[] | undefined,
): readonly McpPlacedOrigin[] {
  return (origins ?? []).filter((origin): origin is McpPlacedOrigin => !("managedLayer" in origin));
}

/** The managed layers among `origins`, each once, in the order the service lists them. */
export function managedLayersOf(
  origins: readonly McpOverrideOrigin[] | undefined,
): readonly McpManagedLayerKind[] {
  const layers = new Set<McpManagedLayerKind>();
  for (const origin of origins ?? []) {
    if ("managedLayer" in origin) {
      layers.add(origin.managedLayer);
    }
  }
  return [...layers];
}
