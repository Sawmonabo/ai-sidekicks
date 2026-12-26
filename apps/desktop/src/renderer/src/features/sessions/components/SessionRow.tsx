import { SessionPositions } from "../hooks/useSessionPositions.js";
import { ChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { memo, useCallback, useContext, useRef, type MemoExoticComponent } from "react";
import type { SessionActivity, SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { STATUS_DOT_WORDS, StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { movedRowIndex } from "#renderer/hooks/useWindowedRovingIndex.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { canOpenSession } from "#renderer/store/session/directory/state.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { SessionMenu } from "../header/components/SessionMenu.js";
import { useRowMenu } from "../hooks/useRowMenu.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { canConvertSession, canEditSession, isRetiredSession } from "../rows/lifecycle.js";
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
  readonly age: string;
  readonly activity: SessionActivity;
}

/** A row's menu and the action replacing its age both leave the current view in place. */
export const SessionRow: MemoExoticComponent<(props: SessionRowProps) => React.JSX.Element> = memo(
  function SessionRow(props: SessionRowProps): React.JSX.Element {
    const { row, activity, cancelOpen, isCurrent, age, hasMenu, onOpen, ...target } = props;
    const { sessionId, state } = row;
    const position = useContext(SessionPositions)?.get(sessionId);
    const { perform, dragging, setEdit } = useSessionActions();
    const menu = useRowMenu(sessionRowKey(sessionId));
    const views = useSessionViews();
    const isBeside = !isCurrent && views.isOnScreen(sessionId);
    const clockLocale = useClockLocale();
    const { text, isUntitled } = sessionDisplayTitleOf(row);
    const detail = sessionRowDetail(row);
    const stamp =
      activity === "running" ? (row.workStartedAt ?? row.lastActivityAt) : row.lastActivityAt;
    const label = detail === undefined ? text : `${text} · ${detail}`;
    const isArchived = state === "archived";
    const isRetired = isRetiredSession(row);
    const canEdit = canEditSession(row);
    const canOpen = canOpenSession(row);
    const archive = isArchived ? "Unarchive" : "Archive";
    const primary = useRef<HTMLButtonElement>(null);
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
            onKeyDown={moveWithinRow}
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
              ref={primary}
              {...target}
              type="button"
              aria-current={isCurrent ? "page" : undefined}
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
                  onOpen(sessionId, canEdit && event.detail === 1);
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
                    <WireFigure value={age} hoverLabel={formatZonedDateTime(stamp, clockLocale)} />
                  </span>
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    tabIndex={-1}
                    ref={holdAction}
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
              <button
                className="meridian-session-row__menu"
                tabIndex={-1}
                ref={holdAction}
                type="button"
                aria-label="Session menu"
                onClick={(event) => {
                  cancelOpen();
                  menu.open(event);
                }}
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

// Tab visits one row control. The horizontal arrows reach its visible
// actions, and vertical movement returns to the next row's primary control.
function moveWithinRow(event: React.KeyboardEvent<HTMLDivElement>): void {
  if (
    event.defaultPrevented ||
    event.nativeEvent.isComposing ||
    event.ctrlKey ||
    event.altKey ||
    event.metaKey ||
    event.shiftKey ||
    (event.key !== "ArrowRight" && event.key !== "ArrowLeft")
  )
    return;
  const buttons = [
    ...event.currentTarget.querySelectorAll<HTMLButtonElement>(
      ":scope > button, :scope > .meridian-session-row__age > button",
    ),
  ].filter((button) => !button.disabled && isVisibleKeyTarget(button));
  const from = buttons.findIndex((button) => button === event.target);
  if (from < 0) return;
  const direction = event.key === "ArrowRight" ? "next" : "previous";
  event.preventDefault();
  buttons[movedRowIndex(direction, from, buttons.length, false)]?.focus({ preventScroll: true });
}
