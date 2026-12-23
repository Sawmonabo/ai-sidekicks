import { TranscriptTime } from "../TranscriptTime/TranscriptTime.js";
import "./TranscriptRowLayout.css";

/** The row supplies its content and actions. The conversation owns their spacing and reveal. */
export interface TranscriptRowLayoutProps {
  readonly authorLabel?: string;
  readonly children?: React.ReactNode;
  readonly footer?: React.ReactNode;
  readonly afterFooter?: React.ReactNode;
  readonly occurredAtIso?: string;
  readonly timePlacement?: "footer" | "footer-end" | "none";
  readonly footerVisibility?: "on-hover" | "always";
}

/** A single reading column with optional actions beneath the text. */
export function TranscriptRowLayout(props: TranscriptRowLayoutProps): React.JSX.Element {
  const { timePlacement = "none", occurredAtIso } = props;
  const time =
    timePlacement !== "none" && occurredAtIso !== undefined ? (
      <TranscriptTime instant={occurredAtIso} />
    ) : null;
  const alignEnd = timePlacement === "footer-end";
  return (
    <article className="meridian-transcript-row-layout" aria-label={props.authorLabel}>
      <div className="meridian-transcript-row-layout__body">{props.children}</div>
      {props.footer == null && time === null ? null : (
        <div
          className="meridian-transcript-row-layout__footer"
          data-align={alignEnd ? "end" : "start"}
          data-visibility={props.footerVisibility ?? "on-hover"}
        >
          {alignEnd ? null : time}
          {props.footer}
          {alignEnd ? time : null}
        </div>
      )}
      {props.afterFooter}
    </article>
  );
}
