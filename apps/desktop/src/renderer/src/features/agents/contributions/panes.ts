import { createElement, lazy, Suspense } from "react";
import type { PaneRegistry } from "#renderer/registries/panes/registry.js";
import { childDispatches } from "#renderer/registries/transcript/child.js";

const AGENTS_PANE_OWNER = "agents";
const DispatchGroup = lazy(async () => ({
  default: (await import("../pane/components/DispatchGroup.js")).DispatchGroup,
}));

/** Load the pane and the conversation's dispatch groups only when they are drawn. */
export function registerAgentsPane(registry: PaneRegistry): void {
  registry.register({
    kind: "agents",
    owner: AGENTS_PANE_OWNER,
    body: () => import("../pane/body.js"),
  });
  childDispatches.register({
    owner: AGENTS_PANE_OWNER,
    render: (props) =>
      createElement(Suspense, { fallback: null }, createElement(DispatchGroup, props)),
  });
}
