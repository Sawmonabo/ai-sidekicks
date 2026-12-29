import { useContext, useRef } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { LiveElapsed } from "#renderer/components/RunningCommandRow/LiveElapsed.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { TranscriptRowLayout } from "../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { ViewportSelectionTrackerContext } from "../viewport/selection/context.js";
import { toolMark } from "./kind.js";
import { toolDisplayName, type ToolLabel } from "#renderer/lib/tool-labels.js";
import "./ToolLine.css";

/** The word and input share one line. The result and its details start under the word. */
export function ToolLine(props: ToolLineProps): React.JSX.Element {
  const clock = useClock();
  const locale = useClockLocale();
  const { open, onToggle } = props;
  const name = toolDisplayName(props);
  const selection = useContext(ViewportSelectionTrackerContext);
  const clearsSelection = useRef(false);
  const mark = toolMark(props);
  return (
    <TranscriptRowLayout authorLabel={name}>
      <div
        className="meridian-tool-card"
        data-session={props.isSession}
        data-quiet={props.isQuiet || undefined}
      >
        <div
          className="meridian-tool-card__header"
          data-foldable={onToggle !== undefined || undefined}
          onPointerDown={(event) => {
            // A click clearing a selection must not also fold the row under it. Its ends may both
            // be outside the drawn rows, leaving no native range for the browser to report.
            clearsSelection.current =
              selection?.selection !== undefined ||
              event.currentTarget.ownerDocument.getSelection()?.isCollapsed === false;
          }}
          onClick={(event) => {
            if (
              !onToggle ||
              clearsSelection.current ||
              (event.target as Element).closest("button, a")
            )
              return;
            if (event.currentTarget.ownerDocument.getSelection()?.isCollapsed !== false) onToggle();
          }}
        >
          <span className="meridian-tool-card__mark" style={{ color: mark.color }}>
            {onToggle ? (
              <HoverLabel text={open ? "Hide details" : "Show details"} textRole="spoken">
                <button
                  className="meridian-disclosure-trigger meridian-tool-card__disclosure"
                  type="button"
                  aria-expanded={open}
                  aria-label={name}
                  onClick={(event) => {
                    if (event.detail === 0 || !clearsSelection.current) onToggle();
                  }}
                >
                  <Glyph name={open ? "chevron-down" : "chevron-right"} />
                </button>
              </HoverLabel>
            ) : null}
            <Glyph name={mark.glyph} />
          </span>
          <div className="meridian-transcript-tool__line">
            <HoverLabel
              text={props.originalName ?? name}
              textRole={props.originalName === undefined ? "visible-text" : "description"}
            >
              <span className="meridian-tool-card__name">{name}</span>
            </HoverLabel>
            {props.subject ? " " : null}
            <HoverLabel
              text={props.subjectTitle}
              textRole={props.abbreviated ? "description" : "visible-text"}
            >
              <span
                ref={props.subjectRef}
                className="meridian-tool-card__subject"
                data-human={props.humanSubject || undefined}
                data-has-changes={props.changes ? true : undefined}
              >
                {props.subject}
              </span>
            </HoverLabel>
            {props.changes ? " " : null}
            {props.changes}
            {props.failed ? " " : null}
            <span className="meridian-tool-card__failure">
              {props.failed ? (
                <>
                  <Glyph name="close" title="Failed" />
                  <span>Failed</span>
                </>
              ) : null}
            </span>
            {props.elapsed === undefined && props.startedAt === undefined ? null : " "}
            <span className="meridian-tool-card__elapsed">
              {props.startedAt !== undefined ? (
                <LiveElapsed clock={clock} locale={locale} startedAt={props.startedAt} />
              ) : props.elapsed !== undefined ? (
                <WireFigure value={props.elapsed} />
              ) : null}
            </span>
          </div>
        </div>
        {open && props.input ? (
          <div className="meridian-transcript-tool__details">{props.input}</div>
        ) : null}
        {open && props.patches ? (
          <div className="meridian-transcript-tool__details">{props.patches}</div>
        ) : null}
        {props.result ? (
          <div className="meridian-tool-card__result" data-failed={props.failed || undefined}>
            <div>{props.result}</div>
          </div>
        ) : null}
        {open && props.children ? (
          <div className="meridian-transcript-tool__details">{props.children}</div>
        ) : null}
        {props.controls ? (
          <div className="meridian-transcript-tool__details">{props.controls}</div>
        ) : null}
      </div>
    </TranscriptRowLayout>
  );
}

interface ToolLineProps extends ToolLabel {
  readonly originalName?: string | undefined;
  readonly humanSubject?: boolean;
  readonly abbreviated?: boolean;
  readonly subject: React.ReactNode;
  readonly subjectTitle?: string;
  readonly subjectRef?: React.Ref<HTMLSpanElement>;
  readonly isSession?: boolean;
  readonly isQuiet?: boolean;
  readonly changes?: React.ReactNode;
  readonly input?: React.ReactNode;
  readonly patches?: React.ReactNode;
  readonly elapsed: string | undefined;
  readonly startedAt?: string | undefined;
  /** The live command still accepts input and can be stopped with its output closed. */
  readonly controls?: React.ReactNode;
  readonly failed: boolean;
  readonly open: boolean;
  readonly onToggle?: (() => void) | undefined;
  readonly result?: React.ReactNode;
  readonly children?: React.ReactNode;
}
