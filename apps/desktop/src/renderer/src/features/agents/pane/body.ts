// The Sidekicks pane body as the registry loads it. Loader-backed, so the list and its sheet stay
// off the initial import graph.

import { createElement } from "react";

import { AgentsPane } from "./AgentsPane.js";
import { paneBodyForKind } from "#renderer/registries/panes/body-for-kind.js";
import { type PaneContext } from "#renderer/registries/panes/context.js";
import { readChildRunLinks } from "#renderer/services/daemon/child-run-links.js";
import { stopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";
import type { AgentsPaneCalls } from "../reads.js";

/** The daemon's calls behind the pane, one object so the models are built once per session. */
const AGENTS_PANE_CALLS: AgentsPaneCalls = { readChildRunLinks, stopAllChildRuns };

/** The pane resolves its own heading and navigation from the selected child. */
export const Body: (context: PaneContext) => React.ReactNode = paneBodyForKind(
  "agents",
  (context) =>
    createElement(AgentsPane, {
      context,
      bridge: context.bridge,
      sessionStore: context.sessionStore,
      calls: AGENTS_PANE_CALLS,
    }),
);
