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
import { canConvertSession } from "../rows/lifecycle.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { drawnSessionActivityOf, sessionRowAge } from "../rows/list-row.js";
import type { SessionListItem, SessionSection } from "../rows/session-list-order.js";
import { SessionNameField } from "./SessionNameField.js";
import { SessionRow } from "./SessionRow.js";

/** Every drawn row keeps its group's drop destination even when its header is outside the window. */
export function SessionRowGroup(props: {
  readonly item: Extract<SessionListItem, { kind: "session" | "section" }>;
  readonly target: WindowedRowTargetProps;
  readonly onToggle: (section: SessionSection) => void;
  readonly onOpen: (sessionId: string, waitForRename: boolean) => void;
  readonly cancelOpen: () => void;
  readonly current: string | undefined;
  readonly nowMilliseconds: number;
}): React.JSX.Element {
  const { nowMilliseconds, item, target } = props;
  const { section } = item;
  const project = section?.project;
  const group = section?.group;
  const { setEdit, perform, dragging } = useSessionActions();

  function canDrop(row: SessionListEntry): boolean {
    return (
      project !== undefined &&
      (row.shape === "chat" ? canConvertSession(row) : row.projectId === project.projectId)
    );
  }

  return (
    <div
      className="meridian-session-list__group"
      data-nested={group !== undefined || undefined}
      data-child={(item.kind === "session" && section !== undefined) || undefined}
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
          target={target}
          onToggle={props.onToggle}
          nowMilliseconds={nowMilliseconds}
        />
      ) : (
        <SessionRow
          row={item.row}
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
  target,
  onToggle,
  nowMilliseconds,
}: {
  readonly section: SessionSection;
  readonly target: WindowedRowTargetProps;
  readonly onToggle: (section: SessionSection) => void;
  readonly nowMilliseconds: number;
}): React.JSX.Element {
  const { project, group, label, prefix, folded: isFolded, activityRows } = section;
  const { edit, setEdit, perform } = useSessionActions();
  const destinations = useSessionDestinations();
  const menu = useRowMenu(section.key);
  const tally = group === undefined ? project?.sessionTally : undefined;
  const activity = activityRows ? groupActivity(activityRows, nowMilliseconds) : undefined;
  const isRenaming =
    group !== undefined && edit?.kind === "renameGroup" && edit.groupId === group.groupId;
  return (
    <>
      {isRenaming ? (
        <SessionNameField edit={edit} initialName={group.name} />
      ) : (
        <HoverLabel
          text={prefix?.description ?? label}
          textRole={prefix ? "description" : "visible-text"}
        >
          <button
            className="meridian-session-list__fold"
            {...target}
            type="button"
            aria-expanded={!isFolded}
            onContextMenu={group === undefined ? undefined : menu.open}
            onClick={(event) => {
              if (group !== undefined && event.detail > 1) {
                setEdit({ kind: "renameGroup", groupId: group.groupId });
              }
              onToggle(section);
            }}
          >
            {activity && (
              <span className="meridian-session-list__activity">
                <StatusDot state={activity} />
                <span className="meridian-visually-hidden">{STATUS_DOT_WORDS[activity]}</span>
              </span>
            )}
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
                    <span key={state} className="meridian-session-list__tally">
                      <StatusDot state={state} />
                      <span className="meridian-visually-hidden">{state}</span>
                      {formatCount(tally[state])}
                    </span>
                  ),
                )}
            <span className="meridian-session-list__chevron">
              <Glyph name="chevron-right" size={GLYPH_SIZE_CHROME} />
            </span>
          </button>
        </HoverLabel>
      )}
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
            <Menu.Item
              className="meridian-session-menu__row"
              onClick={() =>
                destinations.openDraft({ ...projectDestinationOf(project), groupId: group.groupId })
              }
            >
              New session in group
            </Menu.Item>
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

function groupActivity(
  rows: readonly SessionListEntry[],
  now: number,
): SessionListEntry["activity"] {
  const states = new Set(rows.map((row) => drawnSessionActivityOf(row, now)));
  const priority = ["waiting", "failed", "running", "done"] as const;
  return priority.find((state) => states.has(state)) ?? "idle";
}
