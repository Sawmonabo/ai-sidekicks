import { useCallback, useContext, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { BoundChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { ListActionButton } from "#renderer/components/ListActionButton/ListActionButton.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import {
  WindowedListRow,
  type WindowedRowTargetProps,
} from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { ScheduledHandle } from "#renderer/lib/clock.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { unseenCompletionsOf } from "#renderer/store/attention/summary.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import {
  canUseProjectFolder,
  lastProjectListing,
  projectLists,
} from "#renderer/store/projects/list.js";
import {
  canOpenSession,
  lastSessionListing,
  listedSessionOf,
} from "#renderer/store/session/directory/state.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { SESSION_LIST_SEARCH_ID } from "../contributions/navigation.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { SessionMenuAnchor } from "../hooks/useRowMenu.js";
import { useSessionFolds } from "../hooks/useSessionFolds.js";
import { useSessionListWindow } from "../hooks/useSessionListWindow.js";
import { projectPrefixes } from "../rows/project-prefixes.js";
import type { SessionListItem, SessionListReading } from "../rows/session-list-order.js";
import { SessionPositions, useSessionPositions } from "../hooks/useSessionPositions.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { PendingClonesContext } from "../SessionDestinationsProvider.js";
import { NewSessionControl } from "../new-session/components/NewSessionControl.js";
import { sessionRowsChangeAt } from "../rows/list-row.js";
import { sessionDirectoryRows } from "../rows/session-directory-rows.js";
import { SessionListNothing } from "./SessionListNothing.js";
import { SessionListRefusal } from "./SessionListRefusal.js";
import { SessionRowGroup } from "./SessionRowGroup.js";
import { MachineSwitch } from "#renderer/components/MachineSwitch/MachineSwitch.js";
import "./SessionList.css";

const NO_PROJECTS: readonly ProjectListEntry[] = [];
const NO_SESSIONS: readonly SessionListEntry[] = [];

/** One live directory for the picker, search and rows. Opening the picker probes no folders. */
export function SessionList(
  props: Pick<ScreenContext, "bridge" | "frameStore" | "uiStateStore">,
): React.JSX.Element {
  const { bridge, frameStore } = props;
  const current = useWindowStore(frameStore, (state) => routeSessionId(state.route));
  const wasFolded = useRef(frameStore.getState().isFrameFolded);
  const isOpen = useWindowStore(frameStore, (state) => state.sessionsTrackList === "sessions");
  const pickerOpen = useWindowStore(frameStore, (state) => state.newSessionPicker !== undefined);
  const { directory, reading: attention, recheckDirectory } = useAttention();
  const unseenCompletions = unseenCompletionsOf(attention);
  const { edit, isDirectoryCurrent, isServiceUnreachable } = useSessionActions();
  const listed = useLatestRef(directory);
  const projectFeed = projectListFeedFor(bridge);
  const projectList = useProjectList(projectFeed);
  const projects = lastProjectListing(projectList) ?? NO_PROJECTS;
  // A stream can end without another render before a press or a drop reaches the list.
  function isProjectListCurrent(): boolean {
    return (
      projectList.status === "served" &&
      !isServiceUnreachable &&
      projectList.isCurrent?.() !== false &&
      projectLists.stateOf(projectFeed) === projectList
    );
  }
  const hasProjectList = isProjectListCurrent();
  const listing = lastSessionListing(directory);
  const sessions = listing?.sessions ?? NO_SESSIONS;
  const [query, setQuery] = useState("");
  const search = useRef<HTMLInputElement>(null);
  const refusalRef = useCallback<React.RefCallback<HTMLDivElement>>(
    (line) => {
      if (!line) return;
      return () => {
        const { sessionsTrackList, newSessionPicker, isModalDialogOpen } = frameStore.getState();
        if (
          sessionsTrackList === "sessions" &&
          !newSessionPicker &&
          !isModalDialogOpen &&
          line.contains(line.ownerDocument.activeElement)
        ) {
          search.current?.focus({ preventScroll: true });
        }
      };
    },
    [frameStore],
  );
  const { isOnScreen } = useSessionViews();
  const destinations = useSessionDestinations();
  const pending = useContext(PendingClonesContext);
  const canAct = isDirectoryCurrent();
  const clock = useClock();
  const opening = useRef<ScheduledHandle | undefined>(undefined);
  const cancelOpen = useCallback(() => {
    if (opening.current !== undefined) {
      clock.cancel(opening.current);
      opening.current = undefined;
    }
  }, [clock]);
  useLayoutEffect(() => {
    return cancelOpen;
  }, [cancelOpen, isOpen, pickerOpen, bridge]);
  const onOpen = useCallback(
    (sessionId: string, waitForRename: boolean) => {
      cancelOpen();
      if (!waitForRename) {
        destinations.openSession(sessionId);
        return;
      }
      // A second press edits the row in place before navigation would unmount the list.
      const { routeWriteCount } = frameStore.getState();
      opening.current = clock.scheduleTimeout(() => {
        opening.current = undefined;
        const latest = frameStore.getState();
        if (
          latest.routeWriteCount !== routeWriteCount ||
          latest.isModalDialogOpen ||
          latest.newSessionPicker ||
          latest.sessionsTrackList !== "sessions"
        )
          return;
        const row = listedSessionOf(listed.current, sessionId, "lastListed");
        if (row && canOpenSession(row)) destinations.openSession(sessionId);
      }, 300);
    },
    [cancelOpen, clock, destinations, frameStore, listed],
  );
  useLayoutEffect(() => {
    const { isFrameFolded, newSessionPicker } = frameStore.getState();
    const widened = wasFolded.current && !isFrameFolded;
    wasFolded.current = isFrameFolded;
    if (isOpen && !widened && newSessionPicker === undefined) {
      search.current?.focus({ preventScroll: true });
    }
  }, [frameStore, isOpen]);

  const groups = useMemo(
    () => sessionDirectoryRows(sessions, projects, query, edit),
    [sessions, projects, query, edit],
  );
  const recentProjects = useMemo(
    () => (hasProjectList ? projects.filter(canUseProjectFolder) : NO_PROJECTS),
    [hasProjectList, projects],
  );
  const prefixes = useMemo(() => projectPrefixes(projects), [projects]);
  const needle = query.trim().toLowerCase();
  const matchingClones = useMemo(
    () => pending.filter(({ project }) => project.name.toLowerCase().includes(needle)),
    [pending, needle],
  );
  const hasMatches =
    groups.chats.length > 0 ||
    groups.unlisted.length > 0 ||
    groups.archived.length > 0 ||
    groups.projects.some((project) => project.hasMatches);
  const noMatches =
    listing !== undefined &&
    needle.length > 0 &&
    !hasMatches &&
    matchingClones.length === 0 &&
    (groups.hasSessions || pending.length > 0);
  const { isFolded, toggle } = useSessionFolds(props.uiStateStore, needle);
  const chatCount = listing?.chatCount;
  const showChats = chatCount !== undefined && chatCount > 0;
  const showProjectFailure =
    projectList.status === "failed" && projectList.lastProjects === undefined;
  const retryProjects = () => projectLists.reread(projectFeed);
  const sessionRefresh = directory.status === "failed" && directory.lastListing !== undefined;
  const projectRefresh = projectList.status === "failed" && !showProjectFailure;
  const reading = useMemo<SessionListReading>(
    () => ({
      clones: matchingClones,
      showChats,
      showProjectFailure,
      prefixes,
      isFolded,
      isOnScreen: (id) => id === current || isOnScreen(id),
      edit,
    }),
    [matchingClones, showChats, showProjectFailure, prefixes, isFolded, current, isOnScreen, edit],
  );
  const rows = useSessionListWindow({
    groups,
    reading,
    search,
    query,
    clearFilter: () => setQuery(""),
    isOpen,
    cancelOpen,
    ready: listing !== undefined && projectList.status !== "reading",
  });
  const { order } = rows;
  const positions = useSessionPositions(isOpen, order.numbered, pickerOpen);
  const drawn: (SessionListEntry | readonly SessionListEntry[])[] = [];
  for (const { index } of isOpen ? rows.placements : []) {
    const item = order.items[index]!;
    if (item.kind === "session") drawn.push(item.row);
    if (item.kind === "more") drawn.push(item.hidden);
    if (item.kind === "section" && item.section.activityRows) drawn.push(item.section.activityRows);
  }
  const nowMilliseconds = useDrawnInstant(clock, drawn, (instant) =>
    sessionRowsChangeAt(drawn, instant),
  );

  function close(): void {
    frameStore.toggleSessionsTrackList("sessions");
  }
  function clearSearch(): void {
    setQuery("");
    search.current?.focus({ preventScroll: true });
  }
  function draw(item: SessionListItem, target: WindowedRowTargetProps): React.ReactNode {
    switch (item.kind) {
      case "top":
        return (
          <div className="meridian-session-list__top">
            <NewSessionControl
              frameStore={frameStore}
              bridge={bridge}
              destinations={destinations}
              recentProjects={{ entries: recentProjects, isCurrent: isProjectListCurrent }}
            />
            {!groups.hasSessions &&
            (pending.length === 0 || (directory.status === "failed" && !listing)) ? (
              <SessionListNothing
                directory={directory}
                onReadAgain={recheckDirectory}
                refusalRef={refusalRef}
              />
            ) : null}
            {noMatches ? (
              <p className="meridian-session-list__empty">No matching sessions</p>
            ) : null}
          </div>
        );
      case "clone":
        return (
          <button
            {...target}
            className="meridian-session-list__fold"
            type="button"
            onClick={() => {
              cancelOpen();
              frameStore.navigate({ kind: "draft", draftId: item.draft.draftId });
            }}
          >
            <Glyph name="workspace" />
            <span className="meridian-session-list__name">{item.draft.project.name}</span>
            <span className="meridian-session-list__tally">New session</span>
          </button>
        );
      case "chats":
        return chatCount === undefined ? null : (
          <h2>
            <Glyph name="comment" />
            Chats {canAct && <span>{formatCount(chatCount)}</span>}
          </h2>
        );
      case "projects":
        return (
          <>
            {groups.projects.length + groups.unlisted.length > 0 ? (
              <h2>
                <Glyph name="workspace" />
                Projects
                {hasProjectList && groups.unlisted.length === 0 && (
                  <span>{formatCount(groups.projects.length)}</span>
                )}
              </h2>
            ) : null}
            {showProjectFailure && (
              <SessionListRefusal
                refusalRef={refusalRef}
                code="projects-unavailable"
                detail="Couldn't load projects"
                projects={{ state: projectList, retry: retryProjects }}
              />
            )}
          </>
        );
      case "section":
      case "more":
      case "session":
        return (
          <SessionRowGroup
            item={item}
            unseenCompletions={unseenCompletions}
            isProjectListCurrent={isProjectListCurrent}
            target={target}
            current={current}
            nowMilliseconds={nowMilliseconds}
            onOpen={onOpen}
            cancelOpen={cancelOpen}
            onToggle={toggle}
            onShowMore={rows.showMore}
          />
        );
    }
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
        rows.onKeyDown(event);
      }}
    >
      {bridge.web ? (
        <MachineSwitch
          directory={bridge.web.account}
          machineId={bridge.web.machine.machineId}
          select={bridge.web.select}
        />
      ) : null}
      <div className="meridian-session-list__tools">
        <div className="meridian-session-list__search">
          <Glyph name="search" />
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
        {(sessionRefresh || projectRefresh || (isServiceUnreachable && listing !== undefined)) && (
          <SessionListRefusal
            refusalRef={refusalRef}
            className="meridian-session-list__refresh"
            code={
              sessionRefresh
                ? directory.refusal.code
                : projectRefresh
                  ? "projects-unavailable"
                  : "sessions-unavailable"
            }
            detail="Couldn't refresh"
            sessions={sessionRefresh ? { state: directory, retry: recheckDirectory } : undefined}
            projects={projectRefresh ? { state: projectList, retry: retryProjects } : undefined}
          />
        )}
      </div>
      <div ref={rows.scroll} className="meridian-session-list__scroll">
        <SessionMenuAnchor value={rows.holdMenu}>
          <SessionPositions value={positions}>
            <ul className="meridian-session-list__rows" aria-label="Sessions" {...rows.listProps}>
              {rows.placements.map(({ index, start }) => {
                const item = order.items[index]!;
                return (
                  <WindowedListRow
                    as="li"
                    key={item.key}
                    rowIndex={index}
                    totalRowCount={order.items.length}
                    isTabbable={rows.activeIndex === index}
                    {...(rows.measure ? { rowRef: rows.measure } : {})}
                    {...(start === undefined
                      ? {}
                      : { style: { position: "absolute", insetInline: 0, top: start } })}
                  >
                    {(target) => draw(item, target)}
                  </WindowedListRow>
                );
              })}
            </ul>
          </SessionPositions>
        </SessionMenuAnchor>
      </div>
      {(hasMatches || matchingClones.length > 0) && (
        <div className="meridian-session-list__keys">
          <span>↑↓ to move</span> · <span>Enter to open</span> · <span>Esc to close</span>
        </div>
      )}
    </div>
  );
}
