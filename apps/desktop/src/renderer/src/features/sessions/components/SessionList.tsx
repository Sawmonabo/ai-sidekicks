import { useCallback, useContext, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { BoundChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { ListActionButton } from "#renderer/components/ListActionButton/ListActionButton.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { ScheduledHandle } from "#renderer/lib/clock.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canUseProjectFolder, projectLists } from "#renderer/store/projects/list.js";
import { canOpenSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { GLYPH_SIZE_CHROME, GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { SESSION_LIST_SEARCH_ID } from "../contributions/navigation.js";
import { visibleSessionRows } from "../hooks/useSessionNavigation.js";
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
  const wasFolded = useRef(frameStore.getState().isFrameFolded);
  const isOpen = useWindowStore(frameStore, (state) => state.sessionsTrackList === "sessions");
  const positions = useSessionPositions(isOpen);
  const { directory, recheckDirectory } = useAttention();
  const listed = useLatestRef(directory);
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
        const row = listedSessionOf(listed.current, sessionId);
        if (row && canOpenSession(row)) destinations.openSession(sessionId);
      }, 300);
    },
    [cancelOpen, clock, destinations, listed],
  );
  useLayoutEffect(() => {
    const { isFrameFolded, newSessionPicker } = frameStore.getState();
    const widened = wasFolded.current && !isFrameFolded;
    wasFolded.current = isFrameFolded;
    if (isOpen && !widened && edit === undefined && newSessionPicker === undefined) {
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
  const needle = query.trim().toLowerCase();
  const matchingClones = pending.filter(({ project }) =>
    project.name.toLowerCase().includes(needle),
  );
  const hasMatches =
    groups.chats.length > 0 ||
    groups.unlisted.length > 0 ||
    groups.archived.length > 0 ||
    groups.projects.some((project) => project.hasMatches);
  const noMatches =
    directory.status === "served" &&
    needle.length > 0 &&
    !hasMatches &&
    matchingClones.length === 0 &&
    (sessions.length > 0 || pending.length > 0);
  const groupProps = { current, nowMilliseconds, onOpen, cancelOpen, query: needle };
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
          event.defaultPrevented ||
          event.nativeEvent.isComposing ||
          !event.currentTarget.contains(event.target as Node) ||
          frameStore.getState().newSessionPicker !== undefined
        ) {
          return;
        }
        if (event.key === "Escape") {
          event.preventDefault();
          if (query.length === 0) close();
          else clearSearch();
          return;
        }
        if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return;
        const openFirst = event.key === "Enter" && event.target === search.current;
        if (!openFirst && event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
        const list = event.currentTarget;
        const rows = Array.from(visibleSessionRows(list.ownerDocument)).filter(
          (row) => list.contains(row) && !row.disabled,
        );
        const index = rows.findIndex((row) => row === event.target);
        if (!rows.length || (index === -1 && event.target !== search.current)) return;
        event.preventDefault();
        if (openFirst) rows[0]?.click();
        else if (event.key === "ArrowDown") rows[index + 1]?.focus();
        else if (index === 0) search.current?.focus();
        else rows.at(index === -1 ? -1 : index - 1)?.focus();
      }}
    >
      <div className="meridian-session-list__tools">
        <div className="meridian-session-list__search">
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
          {query.length === 0 ? (
            <span className="meridian-session-list__shortcut">
              <BoundChordHint commandId={SESSION_LIST_SEARCH_ID} />
            </span>
          ) : (
            <ListActionButton label="Clear search" glyph="close" onClick={clearSearch} />
          )}
        </div>
        <ListActionButton label="Close sessions list" glyph="chevron-left" onClick={close} />
      </div>
      <div ref={scroll} className="meridian-session-list__scroll">
        <NewSessionControl
          frameStore={frameStore}
          bridge={bridge}
          destinations={destinations}
          recentProjects={recentProjects}
        />
        {matchingClones.map(({ project, draftId }) => (
          <button
            key={draftId}
            className="meridian-session-list__fold"
            type="button"
            onClick={() => frameStore.navigate({ kind: "draft", draftId })}
          >
            <Glyph name="workspace" size={GLYPH_SIZE_ROW} />
            <span className="meridian-session-list__name">{project.name}</span>
            <span className="meridian-session-list__tally">New session</span>
          </button>
        ))}
        <SessionPositions value={positions}>
          {sessions.length === 0 && pending.length === 0 ? (
            <SessionListNothing directory={directory} onReadAgain={recheckDirectory} />
          ) : null}
          {noMatches ? <p className="meridian-session-list__empty">No matching sessions</p> : null}
          {directory.status === "served" && directory.chatCount > 0 ? (
            <>
              <h2>
                <Glyph name="comment" size={GLYPH_SIZE_ROW} />
                Chats <span>{formatCount(directory.chatCount)}</span>
              </h2>
              <SessionRowGroup {...groupProps} label="Chats" rows={groups.chats} />
            </>
          ) : null}
          {groups.projects.length + groups.unlisted.length > 0 ? (
            <h2>
              <Glyph name="workspace" size={GLYPH_SIZE_ROW} />
              Projects
              {projectList.status === "served" && groups.unlisted.length === 0 && (
                <span>{formatCount(groups.projects.length)}</span>
              )}
            </h2>
          ) : null}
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
          {groups.projects.map((section) => (
            <SessionRowGroup
              {...groupProps}
              key={section.project.projectId}
              label={section.project.name}
              project={section.project}
              tally={section.project.sessionTally}
              activityRows={section.allRows}
              hasMatches={section.hasMatches}
              initiallyFolded={false}
              rows={section.rows}
              groups={section.groups}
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
      {hasMatches && (
        <div className="meridian-session-list__keys">
          <span>↑↓ to move</span> · <span>Enter to open</span> · <span>Esc to close</span>
        </div>
      )}
    </div>
  );
}
