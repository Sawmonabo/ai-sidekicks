import { useEffect } from "react";
import { TITLE_BY_PANE_KIND } from "#renderer/components/PaneFrame/PaneFrame.js";
import { RAIL_ENTRY_TEMPLATES } from "#renderer/layout/NavigationRail/NavigationRail.js";
import type { BlockPaneKind } from "#renderer/routing/panes/kinds.js";
import { railDestinationFor } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectOfSession } from "#renderer/store/projects/list.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";

/** Mirror the focused session and project, detached pane or destination in the Window menu. */
export function useWindowTitle(
  ownerWindow: Window,
  route: AppRoute,
  appTitle: string,
  bridge: PlatformBridge,
  pane: BlockPaneKind | undefined,
): void {
  const { directory } = useAttention();
  const projects = useProjectList(projectListFeedFor(bridge));
  useEffect(() => {
    const destination = railDestinationFor(route);
    let title = destination === undefined ? appTitle : RAIL_ENTRY_TEMPLATES[destination].label;
    if (route.kind === "session") {
      const entry = listedSessionOf(directory, route.sessionId);
      const session = listedSessionName(directory, route.sessionId);
      if (entry && session) {
        const subject = entry.shape === "chat" ? "Chat" : projectOfSession(projects, entry)?.name;
        title = pane
          ? `${TITLE_BY_PANE_KIND[pane]} — ${session}`
          : subject
            ? `${session} — ${subject}`
            : session;
      }
    }
    ownerWindow.document.title = title;
  }, [ownerWindow, route, appTitle, directory, projects, pane]);
}
