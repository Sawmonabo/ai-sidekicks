import { SessionPositions } from "../hooks/useSessionPositions.js";
import { ChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { memo, useContext, type MemoExoticComponent } from "react";
import type { SessionActivity, SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { STATUS_DOT_WORDS, StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { SessionMenu } from "../header/components/SessionMenu.js";
import { useRowMenu } from "../hooks/useRowMenu.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import {
  canConvertSession,
  canDeleteSession,
  canEditSession,
  isRetiredSession,
} from "../rows/lifecycle.js";
import { sessionRowDetail } from "../rows/list-row.js";
import { SessionConversion } from "./SessionConversion.js";
import { SessionName } from "./SessionName.js";
import "./SessionRow.css";

interface SessionRowProps {
  readonly row: SessionListEntry;
  readonly onOpen: (sessionId: string, waitForRename: boolean) => void;
  readonly cancelOpen: () => void;
  readonly isCurrent: boolean;
  readonly age: string;
  readonly activity: SessionActivity;
}

/** A row's menu and the action replacing its age both leave the current view in place. */
export const SessionRow: MemoExoticComponent<(props: SessionRowProps) => React.JSX.Element> = memo(
  function SessionRow(props: SessionRowProps): React.JSX.Element {
    const { row, activity, cancelOpen } = props;
    const { sessionId, state } = row;
    const position = useContext(SessionPositions)?.get(sessionId);
    const { bridge, perform, dragging, setEdit } = useSessionActions();
    const menu = useRowMenu();
    const views = useSessionViews();
    const isBeside = !props.isCurrent && views.isOnScreen(sessionId);
    const clockLocale = useClockLocale();
    const { text, isUntitled } = sessionDisplayTitleOf(row);
    const detail = sessionRowDetail(row);
    const stamp =
      activity === "running" ? (row.workStartedAt ?? row.lastActivityAt) : row.lastActivityAt;
    const label = detail === undefined ? text : `${text} · ${detail}`;
    const isArchived = state === "archived";
    const isRetired = isRetiredSession(row);
    const canEdit = canEditSession(row);
    const canDelete = canDeleteSession(row);
    const canOpen = state !== "purgeRequested" && row.historyDamage?.state !== "damaged";
    const hasMenu = canEdit || isArchived || canDelete;
    const archive = isArchived ? "Unarchive" : "Archive";
    return (
      <>
        <SessionName row={row} source="row">
          <div
            className="meridian-session-row"
            data-retired={isRetired}
            data-beside={isBeside}
            onContextMenu={
              hasMenu
                ? (event) => {
                    cancelOpen();
                    menu.open(event);
                  }
                : undefined
            }
          >
            <button
              className="meridian-session-row__open"
              data-session-id={sessionId}
              type="button"
              aria-current={props.isCurrent ? "page" : undefined}
              aria-haspopup={hasMenu ? "menu" : undefined}
              disabled={!canOpen && !hasMenu}
              draggable={row.shape === "chat" ? canConvertSession(row) : canEdit}
              onDragStart={(event) => {
                cancelOpen();
                dragging.current = row;
                event.dataTransfer.effectAllowed = "move";
              }}
              onDragEnd={() => {
                dragging.current = undefined;
              }}
              onClick={(event) => {
                cancelOpen();
                if (!canOpen) {
                  menu.open(event);
                } else if (
                  event.getModifierState(HOST_KEYBOARD_CONVENTION.applicationModifier) &&
                  !views.isOnScreen(sessionId)
                ) {
                  views.openBeside(sessionId);
                } else if (canEdit && event.detail > 1) {
                  setEdit({ kind: "rename", sessionId, source: "row" });
                } else {
                  props.onOpen(sessionId, canEdit && event.detail === 1);
                }
              }}
            >
              <StatusDot state={activity} />
              <HoverLabel text={label} textRole={detail === undefined ? "visible-text" : "spoken"}>
                <span className="meridian-session-row__title" data-untitled={isUntitled}>
                  {text}
                </span>
              </HoverLabel>
              {row.muted ? (
                <HoverLabel text="Notifications muted" textRole="spoken">
                  <span className="meridian-session-row__muted">
                    <Glyph name="bell-off" size={GLYPH_SIZE_CHROME} />
                  </span>
                </HoverLabel>
              ) : null}
              <span className="meridian-visually-hidden">
                {detail === undefined ? "" : `${detail}, `}
                {STATUS_DOT_WORDS[activity]}
                {isBeside ? ", On screen in another view" : ""}
                {row.muted ? ", notifications muted" : ""}
              </span>
            </button>
            <span className="meridian-session-row__age">
              {position !== undefined ? (
                <ChordHint chord={position} />
              ) : state === "closed" ? (
                "Closed"
              ) : state === "purgeRequested" ? (
                "Deleting"
              ) : row.historyDamage !== undefined ? (
                "Damaged"
              ) : (
                <>
                  <span>
                    <WireFigure
                      value={props.age}
                      hoverLabel={formatZonedDateTime(stamp, clockLocale)}
                    />
                  </span>
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    aria-label={`${archive} ${text}`}
                    onClick={() => {
                      cancelOpen();
                      const method = isArchived ? "session.reactivate" : "session.archive";
                      perform(callDaemon(bridge, method, { sessionId }));
                    }}
                  >
                    {archive}
                  </button>
                </>
              )}
            </span>
            {hasMenu ? (
              <button
                className="meridian-session-row__menu"
                type="button"
                aria-label="Session menu"
                onClick={menu.open}
              >
                <Glyph name="more" size={GLYPH_SIZE_CHROME} />
              </button>
            ) : null}
            {menu.anchor === undefined ? null : (
              <SessionMenu row={row} target={{ anchor: menu.anchor, dismiss: menu.dismiss }} />
            )}
          </div>
        </SessionName>
        <SessionConversion row={row} source="row" />
      </>
    );
  },
);
