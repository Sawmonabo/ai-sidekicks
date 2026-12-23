import { Menu } from "@base-ui/react/menu";
import { useState } from "react";
import type { ProjectListEntry, ProjectSessionTally } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry, SessionListGroup } from "@ai-sidekicks/contracts/session/directory";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { STATUS_DOT_WORDS, StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { projectDestinationOf } from "#renderer/services/daemon/folder.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { useRowMenu } from "../hooks/useRowMenu.js";
import { canConvertSession } from "../rows/lifecycle.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { drawnSessionActivityOf, sessionRowAge } from "../rows/list-row.js";
import type { sessionDirectoryRows } from "../rows/session-directory-rows.js";
import { SessionNameField } from "./SessionNameField.js";
import { SessionRow } from "./SessionRow.js";

/** A list of session rows and any subgroups above them. A folded list keeps its current row. */
export function SessionRowGroup(props: {
  readonly label: string;
  readonly rows: readonly SessionListEntry[];
  readonly query: string;
  readonly activityRows?: readonly SessionListEntry[];
  readonly hasMatches?: boolean;
  readonly onOpen: (sessionId: string, waitForRename: boolean) => void;
  readonly cancelOpen: () => void;
  readonly current: string | undefined;
  readonly nowMilliseconds: number;
  readonly initiallyFolded?: boolean;
  readonly tally?: ProjectSessionTally;
  readonly project?: ProjectListEntry | undefined;
  readonly group?: SessionListGroup;
  readonly groups?: ReturnType<typeof sessionDirectoryRows>["projects"][number]["groups"];
}): React.JSX.Element {
  const { nowMilliseconds, rows, label, tally, groups, current, onOpen, project, group } = props;
  const { edit, setEdit, bridge, perform, dragging } = useSessionActions();
  const destinations = useSessionDestinations();
  const menu = useRowMenu();
  const [folded, setFolded] = useState(props.initiallyFolded ?? false);
  const foldedInSearch = useSubjectScopedState(bridge, props.query, () => false);
  const searching = props.query !== "" && (props.hasMatches ?? rows.length > 0);
  const isFolded = folded && (!searching || foldedInSearch.value);
  const activity =
    props.activityRows !== undefined || (group !== undefined && isFolded)
      ? groupActivity(props.activityRows ?? rows, nowMilliseconds)
      : undefined;
  const isRenaming =
    group !== undefined && edit?.kind === "renameGroup" && edit.groupId === group.groupId;
  let visible = rows;
  if (isFolded) {
    const isSelected = (row: SessionListEntry): boolean => row.sessionId === current;
    let selected = rows.find(isSelected);
    if (selected === undefined && groups !== undefined && current !== undefined) {
      for (const subgroup of groups.values()) {
        selected = subgroup.rows.find(isSelected);
        if (selected !== undefined) break;
      }
    }
    visible = selected === undefined ? [] : [selected];
  }

  function canDrop(row: SessionListEntry): boolean {
    return (
      project !== undefined &&
      (row.shape === "chat" ? canConvertSession(row) : row.projectId === project.projectId)
    );
  }

  return (
    <div
      className="meridian-session-list__group"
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
          perform(
            callDaemon(bridge, "session.group.move", {
              sessionId: row.sessionId,
              groupId: group?.groupId ?? null,
            }),
          );
        }
      }}
    >
      {props.initiallyFolded === undefined ? null : isRenaming ? (
        <SessionNameField edit={edit} initialName={group.name} />
      ) : (
        <button
          className="meridian-session-list__fold"
          type="button"
          aria-expanded={!isFolded}
          onContextMenu={group === undefined ? undefined : menu.open}
          onClick={(event) => {
            if (group !== undefined && event.detail > 1) {
              setEdit({ kind: "renameGroup", groupId: group.groupId });
            }
            setFolded(!isFolded);
            if (searching) foldedInSearch.publish(!isFolded);
          }}
        >
          {activity && (
            <span className="meridian-session-list__activity">
              <StatusDot state={activity} />
              <span className="meridian-visually-hidden">{STATUS_DOT_WORDS[activity]}</span>
            </span>
          )}
          <HoverLabel text={label} textRole="visible-text">
            <span className="meridian-session-list__name">{label}</span>
          </HoverLabel>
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
              onClick={() =>
                perform(callDaemon(bridge, "session.group.ungroup", { groupId: group.groupId }))
              }
            >
              Ungroup
            </Menu.Item>
          </OverlayMenuPopup>
        </Menu.Root>
      ) : null}
      {groups !== undefined &&
      edit?.kind === "newGroup" &&
      edit.row.projectId === project?.projectId ? (
        <SessionNameField edit={edit} initialName="" />
      ) : null}
      {isFolded || groups === undefined
        ? null
        : Array.from(groups, ([id, subgroup]) => (
            <SessionRowGroup
              key={id}
              label={`${subgroup.name} · ${formatCount(subgroup.count)}`}
              group={{ groupId: id, name: subgroup.name }}
              project={project}
              initiallyFolded={false}
              rows={subgroup.rows}
              query={props.query}
              current={current}
              onOpen={onOpen}
              cancelOpen={props.cancelOpen}
              nowMilliseconds={nowMilliseconds}
            />
          ))}
      {visible.length === 0 ? null : (
        <ul className="meridian-session-list__rows" aria-label={label}>
          {visible.map((row) => (
            <li key={row.sessionId}>
              <SessionRow
                row={row}
                isCurrent={current === row.sessionId}
                onOpen={onOpen}
                cancelOpen={props.cancelOpen}
                age={sessionRowAge(row, nowMilliseconds)}
                activity={drawnSessionActivityOf(row, nowMilliseconds)}
              />
            </li>
          ))}
        </ul>
      )}
    </div>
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
