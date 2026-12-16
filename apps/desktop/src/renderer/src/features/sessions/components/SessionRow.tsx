import { memo, type MemoExoticComponent } from "react";
import type { SessionActivity, SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { STATUS_DOT_WORDS, StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { sessionRowDetail } from "../rows/list-row.js";
import "./SessionRow.css";

interface SessionRowProps {
  readonly row: SessionListEntry;
  readonly onOpen: (sessionId: string) => void;
  readonly isCurrent: boolean;
  readonly age: string;
  readonly activity: SessionActivity;
}

/** The row draws only when its own reading changes. Its title and detail stay whole on hover. */
export const SessionRow: MemoExoticComponent<(props: SessionRowProps) => React.JSX.Element> = memo(
  function SessionRow(props: SessionRowProps): React.JSX.Element {
    const { row, activity } = props;
    const clockLocale = useClockLocale();
    const { text, isUntitled } = sessionDisplayTitleOf(row);
    const detail = sessionRowDetail(row);
    const stamp =
      activity === "running" ? (row.workStartedAt ?? row.lastActivityAt) : row.lastActivityAt;
    const label = detail === undefined ? text : `${text} · ${detail}`;
    return (
      <button
        className="meridian-session-row"
        type="button"
        aria-current={props.isCurrent ? "page" : undefined}
        disabled={row.state === "purgeRequested"}
        onClick={() => {
          props.onOpen(row.sessionId);
        }}
      >
        <StatusDot state={activity} />
        <HoverLabel text={label} textRole="visible-text">
          <span className="meridian-session-row__title" data-untitled={isUntitled}>
            {text}
          </span>
        </HoverLabel>
        {row.muted ? (
          <HoverLabel text="Notifications muted" textRole="visible-text">
            <span className="meridian-session-row__muted">
              <Glyph name="bell-off" size={GLYPH_SIZE_CHROME} />
            </span>
          </HoverLabel>
        ) : null}
        <WireFigure value={props.age} hoverLabel={formatZonedDateTime(stamp, clockLocale)} />
        <span className="meridian-visually-hidden">
          {STATUS_DOT_WORDS[activity]}
          {detail === undefined ? "" : `, ${detail}`}
          {row.muted ? ", notifications muted" : ""}
        </span>
      </button>
    );
  },
);
