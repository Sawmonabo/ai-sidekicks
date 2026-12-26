import { createContext, useEffect, useRef } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { lastProjectListing } from "#renderer/store/projects/list.js";
import { canOpenSession, lastSessionListing } from "#renderer/store/session/directory/state.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { sessionNavigation } from "../contributions/navigation.js";
import { sessionDirectoryRows } from "../rows/session-directory-rows.js";
import { sessionListOrder } from "../rows/session-list-order.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";

interface OpenSessionList {
  readonly cancelOpen: () => void;
  readonly search: () => void;
  readonly press: (index: number) => void;
  readonly reveal: (sessionId: string) => void;
}

/** The open list takes the window's commands even for a row it has not mounted. */
export const OpenSessionListContext: React.Context<
  React.RefObject<OpenSessionList | undefined> | undefined
> = createContext<React.RefObject<OpenSessionList | undefined> | undefined>(undefined);

/** Numbered presses use visible rows. Next and previous use the entire unfiltered directory. */
export function useSessionNavigation(
  {
    frameStore,
    bridge,
    hasServiceAnswered,
  }: Pick<ScreenContext, "frameStore" | "bridge" | "hasServiceAnswered">,
  isDirectoryCurrent: () => boolean,
): React.RefObject<OpenSessionList | undefined> {
  const list = useRef<OpenSessionList | undefined>(undefined);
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
        list.current?.cancelOpen();
        if (request.kind === "search") {
          if (newSessionPicker) frameStore.dismissNewSessionPicker();
          if (!open) frameStore.toggleSessionsTrackList("sessions");
          list.current?.search();
          return;
        }
        if (request.kind === "open" && open) {
          list.current?.press(request.index);
          return;
        }
        const listing = lastSessionListing(directory);
        if (!listing) return;
        const groups = sessionDirectoryRows(
          listing.sessions,
          lastProjectListing(projects) ?? [],
          "",
        );
        const rows = sessionListOrder(groups, isDirectoryCurrent()).numbered;
        if (request.kind === "open") {
          const row = rows[request.index];
          if (row && canOpenSession(row))
            frameStore.navigate({ kind: "session", sessionId: row.sessionId });
          return;
        }
        const current = route.kind === "session" ? route.sessionId : undefined;
        const index = rows.findIndex((row) => row.sessionId === current);
        const { step } = request;
        const from = index < 0 && step < 0 ? 0 : index;
        for (let offset = 1; offset <= rows.length; offset += 1) {
          const row = rows[(from + step * offset + rows.length) % rows.length];
          if (row && canOpenSession(row) && !isOnScreen(row.sessionId)) {
            frameStore.navigate(
              { kind: "session", sessionId: row.sessionId },
              {
                afterCommit: () => list.current?.reveal(row.sessionId),
              },
            );
            return;
          }
        }
      }),
    [directory, projects, owner, frameStore, isOnScreen, isDirectoryCurrent],
  );
  return list;
}
