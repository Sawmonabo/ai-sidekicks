import { terminalStatus } from "#renderer/lib/conversation-status.js";
import { CoarsePointerContext } from "#renderer/components/OwnerWindow/context.js";
import { SessionPositions } from "../hooks/useSessionPositions.js";
import { ChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { memo, useCallback, useContext, useRef, type MemoExoticComponent } from "react";
import type { SessionActivity, SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { STATUS_DOT_WORDS, StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { moveWithinRow } from "#renderer/components/WindowedListRow/move-within-row.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import {
  canOpenSession,
  canConvertSession,
  canEditSession,
  isRetiredSession,
} from "#renderer/store/session/directory/state.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { SessionMenu } from "../header/components/SessionMenu.js";
import { useRowMenu } from "../hooks/useRowMenu.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import type { WindowedRowTargetProps } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { sessionRowKey } from "../rows/session-list-order.js";
import { sessionRowDetail } from "../rows/list-row.js";
import { SessionConversion } from "./SessionConversion.js";
import { SessionName } from "./SessionName.js";
import "./SessionRow.css";

interface SessionRowProps extends WindowedRowTargetProps {
  readonly row: SessionListEntry;
  readonly onOpen: (sessionId: string, waitForRename: boolean) => void;
  readonly cancelOpen: () => void;
  readonly isCurrent: boolean;
  readonly hasMenu: boolean;
  readonly hasUnseenCompletion: boolean;
  readonly age: string;
  readonly activity: SessionActivity;
}

/** A row's menu and the action replacing its age both leave the current view in place. */
export const SessionRow: MemoExoticComponent<(props: SessionRowProps) => React.JSX.Element> = memo(
  function SessionRow(props: SessionRowProps): React.JSX.Element {
    const {
      row,
      activity,
      cancelOpen,
      isCurrent,
      age,
      hasMenu,
      hasUnseenCompletion,
      onOpen,
      ...target
    } = props;
    const unseen = activity === "done" && hasUnseenCompletion;
    const { sessionId, state, conversation } = row;
    const terminal =
      conversation === undefined || conversation.writer === "available"
        ? undefined
        : conversation.writer === "external"
          ? `Claude in the terminal · ${terminalStatus(conversation)}`
          : terminalStatus(conversation);
    const position = useContext(SessionPositions)?.get(sessionId);
    const { perform, dragging, setEdit, isDirectoryCurrent } = useSessionActions();
    const menu = useRowMenu(sessionRowKey(sessionId), isDirectoryCurrent);
    const canAct = isDirectoryCurrent();
    const views = useSessionViews();
    const isBeside = !isCurrent && views.isOnScreen(sessionId);
    const clockLocale = useClockLocale();
    const { text, isUntitled } = sessionDisplayTitleOf(row);
    const detail = sessionRowDetail(row, canAct);
    const stamp =
      activity === "running" ? (row.workStartedAt ?? row.lastActivityAt) : row.lastActivityAt;
    const label = detail === undefined ? text : `${text} · ${detail}`;
    const isArchived = state === "archived";
    const isRetired = isRetiredSession(row);
    const canEdit = canAct && canEditSession(row);
    const canOpen = canOpenSession(row);
    const archive = isArchived ? "Unarchive" : "Archive";
    const primary = useRef<HTMLButtonElement>(null);
    const title = useRef<HTMLSpanElement>(null);
    const coarse = useContext(CoarsePointerContext);
    const openMenu = (event: React.MouseEvent<HTMLElement>): void => {
      cancelOpen();
      const box = title.current;
      menu.open(event, coarse && box !== null && box.scrollWidth > box.clientWidth);
    };
    // A shortcut label can replace a focused action. Move back to the same
    // row's stop before the button leaves the document.
    const holdAction = useCallback((button: HTMLButtonElement | null) => {
      if (!button) return;
      return () => {
        if (button.ownerDocument.activeElement === button) {
          primary.current?.focus({ preventScroll: true });
        }
      };
    }, []);
    return (
      <>
        <SessionName row={row} source="row">
          <div
            className="meridian-session-row"
            data-retired={isRetired}
            data-beside={isBeside}
            onKeyDown={(event) =>
              moveWithinRow(event, ":scope > button, :scope > .meridian-session-row__age > button")
            }
            data-hold-menu={coarse && hasMenu && canAct ? "" : undefined}
            onContextMenu={hasMenu && canAct ? openMenu : undefined}
          >
            <button
              className="meridian-session-row__open"
              ref={primary}
              {...target}
              type="button"
              aria-current={isCurrent ? "page" : undefined}
              aria-haspopup={hasMenu && canAct ? "menu" : undefined}
              disabled={!canOpen && !(hasMenu && canAct)}
              draggable={
                !coarse && canAct && (row.shape === "chat" ? canConvertSession(row) : canEdit)
              }
              onDragStart={(event) => {
                if (!isDirectoryCurrent()) {
                  event.preventDefault();
                  return;
                }
                cancelOpen();
                dragging.current = row;
                event.dataTransfer.effectAllowed = "move";
              }}
              onDragEnd={() => {
                dragging.current = undefined;
              }}
              onClick={(event) => {
                if (!canOpen) {
                  openMenu(event);
                  return;
                }
                cancelOpen();
                if (
                  event.getModifierState(HOST_KEYBOARD_CONVENTION.applicationModifier) &&
                  !views.isOnScreen(sessionId)
                ) {
                  views.openBeside(sessionId);
                } else if (canEdit && event.detail > 1) {
                  setEdit({ kind: "rename", sessionId, source: "row" });
                } else {
                  onOpen(sessionId, canEdit && event.detail === 1);
                }
              }}
            >
              <StatusDot state={activity} unseen={unseen} />
              <HoverLabel text={label} textRole={detail === undefined ? "visible-text" : "spoken"}>
                <span
                  ref={title}
                  className="meridian-session-row__title"
                  data-untitled={isUntitled}
                >
                  {text}
                </span>
              </HoverLabel>
              {terminal === undefined ? null : (
                <HoverLabel text={terminal} textRole="spoken">
                  <span className="meridian-session-row__indicator">
                    <Glyph name="lock" />
                  </span>
                </HoverLabel>
              )}
              {row.muted ? (
                <HoverLabel text="Notifications muted" textRole="spoken">
                  <span className="meridian-session-row__indicator">
                    <Glyph name="bell-off" />
                  </span>
                </HoverLabel>
              ) : null}
              <span className="meridian-visually-hidden">
                {detail === undefined ? "" : `${detail}, `}
                {isBeside ? "On screen in another view, " : ""}
                {unseen ? "Unseen, " : ""}
                {STATUS_DOT_WORDS[activity]}
                {terminal === undefined ? "" : `, ${terminal}`}
                {row.muted ? ", notifications muted" : ""}
              </span>
            </button>
            <span className="meridian-session-row__age">
              {position !== undefined ? (
                <ChordHint chord={position} />
              ) : row.frozen ? (
                "Read-only"
              ) : state === "closed" ? (
                "Closed"
              ) : state === "purgeRequested" ? (
                "Deleting"
              ) : row.historyDamage !== undefined ? (
                "Damaged"
              ) : (
                <>
                  <span>
                    <WireFigure value={age} hoverLabel={formatZonedDateTime(stamp, clockLocale)} />
                  </span>
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    tabIndex={-1}
                    ref={canAct ? holdAction : undefined}
                    disabled={!canAct}
                    aria-label={`${archive} ${text}`}
                    onClick={() => {
                      cancelOpen();
                      const method = isArchived ? "session.reactivate" : "session.archive";
                      perform(method, { sessionId });
                    }}
                  >
                    {archive}
                  </button>
                </>
              )}
            </span>
            {hasMenu ? (
              <HoverLabel text="Session menu" textRole="name">
                <button
                  className="meridian-session-row__menu"
                  tabIndex={-1}
                  ref={canAct ? holdAction : undefined}
                  disabled={!canAct}
                  type="button"
                  onClick={openMenu}
                >
                  <Glyph name="more" />
                </button>
              </HoverLabel>
            ) : null}
            {menu.anchor === undefined ? null : (
              <SessionMenu
                row={row}
                target={{
                  anchor: menu.anchor,
                  dismiss: menu.dismiss,
                  title: menu.showTitle ? text : undefined,
                }}
              />
            )}
          </div>
        </SessionName>
        <SessionConversion row={row} source="row" />
      </>
    );
  },
);
