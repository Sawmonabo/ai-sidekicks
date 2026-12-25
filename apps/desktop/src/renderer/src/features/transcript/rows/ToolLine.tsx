import { useContext, useRef } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { TranscriptRowLayout } from "../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { ViewportSelectionTrackerContext } from "../viewport/selection/context.js";
import { toolMark } from "./kind.js";
import "./ToolLine.css";

/** The word and input share one line. The result and its details start under the word. */
export function ToolLine(props: ToolLineProps): React.JSX.Element {
  const { word, open, onToggle } = props;
  const name = props.server === undefined ? word : `${word} · ${props.server}`;
  const selection = useContext(ViewportSelectionTrackerContext);
  const clearsSelection = useRef(false);
  const mark = toolMark(props.isSession ? "Session" : word);
  return (
    <TranscriptRowLayout authorLabel={word}>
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
            <Glyph name={mark.glyph} size={GLYPH_SIZE_CHROME} />
          </span>
          <div className="meridian-transcript-tool__line">
            <HoverLabel
              text={props.originalName ?? name}
              textRole={props.originalName === undefined ? "visible-text" : "description"}
            >
              <span className="meridian-tool-card__name">{name}</span>
            </HoverLabel>
            {props.subject ? " " : null}
            <HoverLabel text={props.subjectTitle} textRole="visible-text">
              <span
                ref={props.subjectRef}
                className="meridian-tool-card__subject"
                data-has-changes={props.changes ? true : undefined}
              >
                {props.subject}
              </span>
            </HoverLabel>
            {props.changes ? " " : null}
            {props.changes}
            {props.failed ? " " : null}
            {props.failed ? (
              <span className="meridian-tool-card__failure">
                <Glyph name="close" size={GLYPH_SIZE_CHROME} title="Failed" />
                <span>Failed</span>
              </span>
            ) : null}
            {props.elapsed === undefined ? null : " "}
            {props.elapsed === undefined ? null : (
              <span className="meridian-tool-card__elapsed">
                <WireFigure value={props.elapsed} />
              </span>
            )}
            {onToggle ? (
              <button
                className="meridian-tool-card__disclosure"
                type="button"
                aria-expanded={open}
                aria-label={word}
                onClick={onToggle}
              >
                <Glyph size={GLYPH_SIZE_CHROME} name={open ? "chevron-down" : "chevron-right"} />
              </button>
            ) : null}
          </div>
        </div>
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
      </div>
    </TranscriptRowLayout>
  );
}

interface ToolLineProps {
  readonly word: string;
  readonly originalName?: string | undefined;
  readonly server?: string | undefined;
  readonly subject: React.ReactNode;
  readonly subjectTitle?: string;
  readonly subjectRef?: React.Ref<HTMLSpanElement>;
  readonly isSession?: boolean;
  readonly isQuiet?: boolean;
  readonly changes?: React.ReactNode;
  readonly patches?: React.ReactNode;
  readonly elapsed: string | undefined;
  readonly failed: boolean;
  readonly open: boolean;
  readonly onToggle?: (() => void) | undefined;
  readonly result?: React.ReactNode;
  readonly children?: React.ReactNode;
}
