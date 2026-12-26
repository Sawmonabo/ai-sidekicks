import { Menu } from "@base-ui/react/menu";
import type { WindowedRowTargetProps } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { STATUS_DOT_WORDS, StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { projectDestinationOf } from "#renderer/services/daemon/folder.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { useRowMenu } from "../hooks/useRowMenu.js";
import { canConvertSession } from "#renderer/store/session/directory/state.js";
import { isProjectListed } from "../rows/lifecycle.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { drawnSessionActivityOf, sessionRowAge } from "../rows/list-row.js";
import type { SessionListItem, SessionSection } from "../rows/session-list-order.js";
import { SessionNameField } from "./SessionNameField.js";
import { SessionRow } from "./SessionRow.js";

/** Every drawn row keeps its group's drop destination even when its header is outside the window. */
export function SessionRowGroup(props: {
  readonly item: Extract<SessionListItem, { kind: "session" | "section" | "more" }>;
  readonly unseenCompletions: ReadonlySet<string> | undefined;
  readonly isProjectListCurrent: () => boolean;
  readonly target: WindowedRowTargetProps;
  readonly onToggle: (section: SessionSection) => void;
  readonly onShowMore: (item: Extract<SessionListItem, { kind: "more" }>) => void;
  readonly onOpen: (sessionId: string, waitForRename: boolean) => void;
  readonly cancelOpen: () => void;
  readonly current: string | undefined;
  readonly nowMilliseconds: number;
}): React.JSX.Element {
  const { nowMilliseconds, item, target } = props;
  const { section } = item;
  const project = section?.project;
  const group = section?.group;
  const { setEdit, perform, dragging, isDirectoryCurrent } = useSessionActions();

  function canDrop(row: SessionListEntry): boolean {
    return (
      project !== undefined &&
      isDirectoryCurrent() &&
      props.isProjectListCurrent() &&
      isProjectListed(project) &&
      (row.shape === "chat" ? canConvertSession(row) : row.projectId === project.projectId)
    );
  }

  return (
    <div
      className="meridian-session-list__group"
      data-nested={group !== undefined || undefined}
      data-child={(item.kind !== "section" && section !== undefined) || undefined}
      onDragOver={(event) => {
        if (dragging.current !== undefined && canDrop(dragging.current)) {
          event.preventDefault();
          event.dataTransfer.dropEffect = "move";
        }
      }}
      onDrop={(event) => {
        const row = dragging.current;
        if (row === undefined || !canDrop(row) || project === undefined) return;
        event.preventDefault();
        event.stopPropagation();
        dragging.current = undefined;
        if (row.shape === "chat") {
          setEdit({
            kind: "convert",
            source: "row",
            sessionId: row.sessionId,
            initialPath: project.folderPath,
          });
        } else if (row.group?.groupId !== group?.groupId) {
          perform("session.group.move", {
            sessionId: row.sessionId,
            groupId: group?.groupId ?? null,
          });
        }
      }}
    >
      {item.kind === "section" ? (
        <SectionHeader
          section={item.section}
          isProjectListCurrent={props.isProjectListCurrent}
          target={target}
          onToggle={props.onToggle}
          nowMilliseconds={nowMilliseconds}
        />
      ) : item.kind === "more" ? (
        <button
          className="meridian-session-list__fold meridian-session-list__more"
          {...target}
          type="button"
          onClick={() => props.onShowMore(item)}
        >
          {isDirectoryCurrent() ? `Show ${formatCount(item.hidden.length)} more` : "Show more"}
          <GroupActivity rows={item.hidden} now={nowMilliseconds} />
        </button>
      ) : (
        <SessionRow
          row={item.row}
          hasUnseenCompletion={props.unseenCompletions?.has(item.row.sessionId) === true}
          hasMenu={item.hasMenu}
          isCurrent={props.current === item.row.sessionId}
          {...target}
          onOpen={props.onOpen}
          cancelOpen={props.cancelOpen}
          age={sessionRowAge(item.row, nowMilliseconds)}
          activity={drawnSessionActivityOf(item.row, nowMilliseconds)}
        />
      )}
    </div>
  );
}

function SectionHeader({
  section,
  isProjectListCurrent,
  target,
  onToggle,
  nowMilliseconds,
}: {
  readonly section: SessionSection;
  readonly isProjectListCurrent: () => boolean;
  readonly target: WindowedRowTargetProps;
  readonly onToggle: (section: SessionSection) => void;
  readonly nowMilliseconds: number;
}): React.JSX.Element {
  const { project, group, label, prefix, folded: isFolded, activityRows } = section;
  const { edit, setEdit, perform, isDirectoryCurrent } = useSessionActions();
  const destinations = useSessionDestinations();
  const menu = useRowMenu(section.key, isDirectoryCurrent);
  const hasProjectList = isProjectListCurrent();
  const tally = group === undefined ? project?.sessionTally : undefined;
  const isRenaming =
    group !== undefined && edit?.kind === "renameGroup" && edit.groupId === group.groupId;
  return (
    <>
      {isRenaming ? (
        <SessionNameField edit={edit} initialName={group.name} />
      ) : isProjectListed(project) ? (
        <HoverLabel
          text={prefix?.description ?? label}
          textRole={prefix ? "description" : "visible-text"}
        >
          <button
            className="meridian-session-list__fold"
            {...target}
            type="button"
            aria-expanded={!isFolded}
            data-hold-menu={group !== undefined && isDirectoryCurrent() ? "" : undefined}
            onContextMenu={group === undefined || !isDirectoryCurrent() ? undefined : menu.open}
            onClick={(event) => {
              if (group !== undefined && event.detail > 1) {
                setEdit({ kind: "renameGroup", groupId: group.groupId });
              }
              onToggle(section);
            }}
          >
            <span className="meridian-session-list__heading">
              {prefix && <bdi className="meridian-session-list__prefix">{prefix.text}</bdi>}
              <span className="meridian-session-list__name" data-hover-label-overflow="">
                {label}
              </span>
            </span>
            {tally === undefined
              ? null
              : TALLY_STATES.map((state) =>
                  tally[state] === 0 ? null : (
                    <span
                      key={state}
                      className="meridian-session-list__tally"
                      aria-hidden={!hasProjectList || undefined}
                    >
                      <StatusDot state={state} />
                      {formatCount(tally[state])}
                      <span className="meridian-visually-hidden">{STATUS_DOT_WORDS[state]}</span>
                    </span>
                  ),
                )}
            <span className="meridian-session-list__chevron">
              <Glyph name="chevron-right" size={GLYPH_SIZE_CHROME} />
            </span>
            {activityRows && <GroupActivity rows={activityRows} now={nowMilliseconds} />}
          </button>
        </HoverLabel>
      ) : null}
      {menu.anchor !== undefined && group !== undefined && project !== undefined ? (
        <Menu.Root
          open
          onOpenChange={(open) => {
            if (!open) menu.dismiss();
          }}
        >
          <OverlayMenuPopup anchor={menu.anchor} className="meridian-session-menu">
            <Menu.Item
              className="meridian-session-menu__row"
              onClick={() => setEdit({ kind: "renameGroup", groupId: group.groupId })}
            >
              Rename group…
            </Menu.Item>
            {hasProjectList && (
              <Menu.Item
                className="meridian-session-menu__row"
                onClick={() => {
                  if (!isProjectListCurrent() || !isDirectoryCurrent()) return;
                  destinations.openDraft({
                    ...projectDestinationOf(project),
                    groupId: group.groupId,
                  });
                }}
              >
                New session in group
              </Menu.Item>
            )}
            <Menu.Item
              className="meridian-session-menu__row"
              onClick={() => perform("session.group.ungroup", { groupId: group.groupId })}
            >
              Ungroup
            </Menu.Item>
          </OverlayMenuPopup>
        </Menu.Root>
      ) : null}
      {group === undefined &&
      edit?.kind === "newGroup" &&
      edit.row.projectId === project?.projectId ? (
        <SessionNameField key={edit.row.sessionId} edit={edit} initialName="" />
      ) : null}
    </>
  );
}

const TALLY_STATES = ["running", "waiting", "done"] as const;

function GroupActivity({
  rows,
  now,
}: {
  readonly rows: readonly SessionListEntry[];
  readonly now: number;
}): React.JSX.Element {
  const states = new Set<SessionListEntry["activity"]>();
  for (const row of rows) states.add(drawnSessionActivityOf(row, now));
  const priority = ["waiting", "failed", "running", "done"] as const;
  const activity = priority.find((state) => states.has(state)) ?? "idle";
  return (
    <>
      <span className="meridian-session-list__activity">
        <StatusDot state={activity} />
      </span>
      <span className="meridian-visually-hidden">{STATUS_DOT_WORDS[activity]}</span>
    </>
  );
}
