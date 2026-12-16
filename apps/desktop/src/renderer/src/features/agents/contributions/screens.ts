import type { ScreenRegistry } from "#renderer/registries/screens/registry.js";

/** Load the Sidekicks library on first use. */
export function registerAgentsScreen(registry: ScreenRegistry): void {
  registry.register({
    name: "sidekicks",
    owner: "agents",
    body: () => import("../AgentsScreen.js"),
  });
}
