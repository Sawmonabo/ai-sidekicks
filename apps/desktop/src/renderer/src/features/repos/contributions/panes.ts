// The project review and chat file panes.

import type { PaneRegistry } from "#renderer/registries/panes/registry.js";
import { REPOS_FEATURE_OWNER } from "./owner.js";

/** Register the two file readers with their own layout identities. */
export function registerReposPanes(registry: PaneRegistry): void {
  registry.register({
    kind: "file",
    owner: REPOS_FEATURE_OWNER,
    body: () => import("./FilePaneBody.js"),
  });
  registry.register({
    kind: "diff",
    owner: REPOS_FEATURE_OWNER,
    // Loader-backed: the diff parser and row renderer are the largest block this feature
    // would put on the first-paint import graph.
    body: () => import("./diff-pane-body.js"),
  });
}
