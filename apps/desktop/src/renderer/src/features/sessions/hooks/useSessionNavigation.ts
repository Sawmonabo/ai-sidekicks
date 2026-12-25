import { useEffect } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canOpenSession } from "#renderer/store/session/directory/state.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { sessionNavigation } from "../contributions/navigation.js";
import { sessionDirectoryRows } from "../rows/session-directory-rows.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";

/** Numbered presses use visible rows. Next and previous use the entire unfiltered directory. */
export function useSessionNavigation({
  frameStore,
  bridge,
  hasServiceAnswered,
}: Pick<ScreenContext, "frameStore" | "bridge" | "hasServiceAnswered">): void {
  const owner = useOwnerWindow();
  const { directory } = useAttention();
  const projects = useProjectList(projectListFeedFor(bridge), hasServiceAnswered);
  const { isOnScreen } = useSessionViews();
  useEffect(
    () =>
      sessionNavigation.subscribe(({ document, request }) => {
        if (document !== owner.document) return;
        const { route, sessionsTrackList, newSessionPicker } = frameStore.getState();
        const open = sessionsTrackList === "sessions";
        if (request.kind === "search") {
          if (newSessionPicker) frameStore.dismissNewSessionPicker();
          if (!open) frameStore.toggleSessionsTrackList("sessions");
          document.querySelector<HTMLInputElement>(".meridian-session-list__search input")?.focus();
          return;
        }
        if (request.kind === "open" && open) {
          visibleSessionRows(document)[request.index]?.click();
          return;
        }
        if (directory.status !== "served") return;
        const groups = sessionDirectoryRows(
          directory.sessions,
          projects.status === "served" ? projects.projects : [],
          "",
        );
        const rows = [
          ...groups.chats,
          ...groups.projects.flatMap((project) => [
            ...[...project.groups.values()].flatMap((group) => group.rows),
            ...project.rows,
          ]),
          ...groups.unlisted,
          ...groups.archived,
        ];
        const current = route.kind === "session" ? route.sessionId : undefined;
        const index = rows.findIndex((row) => row.sessionId === current);
        const step = request.kind === "step" ? request.step : 1;
        const from = index < 0 && step < 0 ? 0 : index;
        for (let offset = 1; offset <= rows.length; offset += 1) {
          const row =
            rows[
              request.kind === "open"
                ? request.index
                : (from + step * offset + rows.length) % rows.length
            ];
          if (
            row &&
            canOpenSession(row) &&
            (request.kind === "open" || !isOnScreen(row.sessionId))
          ) {
            frameStore.navigate({ kind: "session", sessionId: row.sessionId });
            return;
          }
          if (request.kind === "open") return;
        }
      }),
    [directory, projects, owner, frameStore, isOnScreen],
  );
}

/** Folded and filtered rows have no control, so they take no number. */
export function visibleSessionRows(document: Document): NodeListOf<HTMLButtonElement> {
  return document.querySelectorAll<HTMLButtonElement>(".meridian-session-row__open");
}
