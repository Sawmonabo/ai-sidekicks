import type {
  McpServerBindingRef,
  McpServerInventoryEntry,
} from "@ai-sidekicks/contracts/mcp/server";
import { structuralKey } from "#renderer/lib/structural-key.js";

/** Identify one binding, keeping same-named servers in different scopes or distributions apart. */
export function mcpBindingKeyOf(binding: McpServerBindingRef): string {
  switch (binding.scope) {
    case "user":
    case "managed":
      return structuralKey([binding.provider, binding.scope, binding.serverName]);
    case "project":
    case "local":
      return structuralKey(
        binding.place?.distro === undefined
          ? [binding.provider, binding.scope, binding.scopeRef, binding.serverName]
          : [
              binding.provider,
              binding.scope,
              binding.scopeRef,
              binding.place.distro,
              binding.serverName,
            ],
      );
    case "plugin":
    case "connector":
      return structuralKey([binding.provider, binding.scope, binding.scopeRef, binding.serverName]);
  }
}

/** Keep only the server identity. Its configuration and tool settings stay in the inventory. */
export function bindingOf(entry: McpServerInventoryEntry): McpServerBindingRef {
  const { provider, serverName } = entry;
  switch (entry.scope) {
    case "user":
    case "managed":
      return { provider, scope: entry.scope, serverName };
    case "project":
    case "local":
      return entry.place === undefined
        ? { provider, scope: entry.scope, scopeRef: entry.scopeRef, serverName }
        : {
            provider,
            scope: entry.scope,
            scopeRef: entry.scopeRef,
            place: entry.place,
            serverName,
          };
    case "plugin":
      return { provider, scope: "plugin", scopeRef: entry.scopeRef, serverName };
    case "connector":
      return { provider, scope: "connector", scopeRef: entry.scopeRef, serverName };
  }
}
