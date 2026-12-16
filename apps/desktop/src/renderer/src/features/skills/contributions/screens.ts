import type { ScreenRegistry } from "#renderer/registries/screens/registry.js";

/** Load the skill library and folder editor together on first use. */
export function registerSkillsScreen(registry: ScreenRegistry): void {
  registry.register({
    name: "skills",
    owner: "skills",
    body: () => import("../SkillsScreen.js"),
  });
}
