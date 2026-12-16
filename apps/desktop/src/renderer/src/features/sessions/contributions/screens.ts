import { createElement } from "react";

import type { ScreenRegistry } from "#renderer/registries/screens/registry.js";
import { SessionsScreen } from "../SessionsScreen.js";

/** Register the start screen and load the draft controls when a person makes a pick. */
export function registerSessionsScreen(registry: ScreenRegistry): void {
  registry.register({
    name: "sessions",
    owner: "sessions",
    render: (context) => createElement(SessionsScreen, { frameStore: context.frameStore }),
  });
  registry.register({
    name: "draft",
    owner: "sessions",
    body: async () => ({ Body: (await import("../DraftScreen.js")).DraftScreen }),
  });
}
