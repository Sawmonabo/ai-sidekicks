import { useCallback, useContext, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import type { ScheduledHandle } from "#renderer/lib/clock.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canUseProjectFolder, projectLists } from "#renderer/store/projects/list.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { SessionPositions, useSessionPositions } from "../hooks/useSessionPositions.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { PendingClonesContext } from "../SessionDestinationsProvider.js";
import { NewSessionControl } from "../new-session/components/NewSessionControl.js";
import { sessionRowsChangeAt } from "../rows/list-row.js";
import { sessionDirectoryRows } from "../rows/session-directory-rows.js";
import { SessionListNothing } from "./SessionListNothing.js";
import { SessionRowGroup } from "./SessionRowGroup.js";
import "./SessionList.css";

const NO_PROJECTS: readonly ProjectListEntry[] = [];
const NO_SESSIONS: readonly SessionListEntry[] = [];

/** One live directory for the picker, search and rows. Opening the picker probes no folders. */
export function SessionList(
  props: Pick<ScreenContext, "bridge" | "frameStore">,
): React.JSX.Element {
  const { bridge, frameStore } = props;
  const current = useWindowStore(frameStore, (state) => routeSessionId(state.route));
  const isOpen = useWindowStore(frameStore, (state) => state.sessionsTrackList === "sessions");
  const positions = useSessionPositions(isOpen);
  const { directory, recheckDirectory } = useAttention();
  const projectFeed = projectListFeedFor(bridge);
  const projectList = useProjectList(projectFeed);
  const projects = projectList.status === "served" ? projectList.projects : NO_PROJECTS;
  const sessions = directory.status === "served" ? directory.sessions : NO_SESSIONS;
  const [query, setQuery] = useState("");
  const search = useRef<HTMLInputElement>(null);
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const destinations = useSessionDestinations();
  const pending = useContext(PendingClonesContext);
  const { edit } = useSessionActions();
  const clock = useClock();
  const opening = useRef<ScheduledHandle | undefined>(undefined);
  const cancelOpen = useCallback(() => {
    if (opening.current !== undefined) {
      clock.cancel(opening.current);
      opening.current = undefined;
    }
  }, [clock]);
  useLayoutEffect(() => {
    if (!isOpen) cancelOpen();
    return cancelOpen;
  }, [cancelOpen, isOpen]);
  const onOpen = useCallback(
    (sessionId: string, waitForRename: boolean) => {
      cancelOpen();
      if (!waitForRename) {
        destinations.openSession(sessionId);
        return;
      }
      // A second press edits the row in place before navigation would unmount the list.
      opening.current = clock.scheduleTimeout(() => {
        opening.current = undefined;
        destinations.openSession(sessionId);
      }, 300);
    },
    [cancelOpen, clock, destinations],
  );
  useLayoutEffect(() => {
    if (isOpen && edit === undefined && frameStore.getState().newSessionPicker === undefined) {
      search.current?.focus({ preventScroll: true });
    }
  }, [frameStore, isOpen, edit]);

  const groups = useMemo(
    () => sessionDirectoryRows(sessions, projects, query),
    [sessions, projects, query],
  );
  const recentProjects = useMemo(() => projects.filter(canUseProjectFolder), [projects]);
  const nowMilliseconds = useDrawnInstant(clock, sessions, (instant) =>
    sessionRowsChangeAt(sessions, instant),
  );
  const groupProps = { current, nowMilliseconds, onOpen, cancelOpen };
  function close(): void {
    frameStore.toggleSessionsTrackList("sessions");
  }
  function clearSearch(): void {
    setQuery("");
    search.current?.focus({ preventScroll: true });
  }
  return (
    <div
      className="meridian-session-list"
      onKeyDown={(event) => {
        if (
          event.key !== "Escape" ||
          event.defaultPrevented ||
          !event.currentTarget.contains(event.target as Node) ||
          frameStore.getState().newSessionPicker !== undefined
        ) {
          return;
        }
        event.preventDefault();
        if (query.length === 0) {
          close();
        } else {
          clearSearch();
        }
      }}
    >
      <div className="meridian-session-list__tools">
        <label className="meridian-session-list__search">
          <Glyph name="search" size={GLYPH_SIZE_CHROME} />
          <input
            ref={search}
            type="search"
            placeholder="Search sessions"
            aria-label="Search sessions"
            value={query}
            onChange={(event) => {
              setQuery(event.target.value);
            }}
          />
        </label>
        {query.length === 0 ? null : (
          <HoverLabel text="Clear search" textRole="name">
            <button type="button" onClick={clearSearch}>
              <Glyph name="close" size={GLYPH_SIZE_CHROME} />
            </button>
          </HoverLabel>
        )}
        <HoverLabel text="Close sessions list" textRole="name">
          <button type="button" onClick={close}>
            <Glyph name="close" size={GLYPH_SIZE_CHROME} />
          </button>
        </HoverLabel>
      </div>
      <div ref={scroll} className="meridian-session-list__scroll">
        <NewSessionControl
          frameStore={frameStore}
          bridge={bridge}
          destinations={destinations}
          recentProjects={recentProjects}
        />
        {pending
          .filter(({ project }) => project.name.toLowerCase().includes(query.toLowerCase()))
          .map(({ project, draftId }) => (
            <button
              key={draftId}
              className="meridian-session-list__fold"
              type="button"
              onClick={() => frameStore.navigate({ kind: "draft", draftId })}
            >
              <span className="meridian-session-list__name">{project.name}</span>
              <span className="meridian-session-list__tally">New session</span>
            </button>
          ))}
        <SessionPositions value={positions}>
          {sessions.length === 0 && pending.length === 0 ? (
            <SessionListNothing directory={directory} onReadAgain={recheckDirectory} />
          ) : null}
          {directory.status === "served" && directory.chatCount > 0 ? (
            <>
              <h2>
                Chats <span>{formatCount(directory.chatCount)}</span>
              </h2>
              <SessionRowGroup {...groupProps} label="Chats" rows={groups.chats} />
            </>
          ) : null}
          {groups.projects.length + groups.unlisted.length > 0 ? <h2>Projects</h2> : null}
          {projectList.status === "failed" ? (
            <InlineRefusal
              isQuiet
              code="projects-unavailable"
              detail="Couldn't load projects"
              onTryAgain={
                projectList.retryStanding === "spent"
                  ? () => projectLists.reread(projectFeed)
                  : undefined
              }
            />
          ) : null}
          {groups.projects.map(({ project, groups: subgroups, rows }) => (
            <SessionRowGroup
              {...groupProps}
              key={project.projectId}
              label={project.name}
              project={project}
              tally={project.sessionTally}
              initiallyFolded={false}
              rows={rows}
              groups={subgroups}
            />
          ))}
          {groups.unlisted.length === 0 ? null : (
            <SessionRowGroup {...groupProps} label="Projects" rows={groups.unlisted} />
          )}
          {groups.archivedCount === 0 ? null : (
            <SessionRowGroup
              {...groupProps}
              label={`Archived (${formatCount(groups.archivedCount)})`}
              initiallyFolded
              rows={groups.archived}
            />
          )}
        </SessionPositions>
      </div>
    </div>
  );
}
