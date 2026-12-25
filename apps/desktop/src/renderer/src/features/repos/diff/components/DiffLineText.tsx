import { HighlightedRange } from "#renderer/components/Markdown/highlight/HighlightedSource.js";
import { useDiffLineSyntax } from "../hooks/useDiffLineSyntax.js";
import type { DiffLine, DiffSide } from "../model.js";
import type { DiffLineRow } from "../rows/model.js";
import type { DiffSyntax } from "../syntax.js";
import { DIFF_LINE_KIND_LABELS, DIFF_LINE_SIGNS } from "../rows/row-text.js";
import type { IntralineReading } from "../intraline/segment-cache.js";

/** Both looks draw the same sign and syntax spans, including inside a changed word. */
export function DiffLineText(props: {
  readonly line: DiffLine;
  readonly reading: IntralineReading;
  readonly row: DiffLineRow;
  readonly syntax: DiffSyntax | undefined;
  readonly side?: DiffSide;
}): React.JSX.Element {
  const { line } = props;
  const side = props.side ?? (line.kind === "delete" ? "base" : "head");
  const { code, color, reading } = useDiffLineSyntax(props.syntax, props.row, side, props.reading);
  let offset = color?.start ?? 0;
  return (
    <>
      <span className="meridian-diff__sign" aria-hidden="true">
        {DIFF_LINE_SIGNS[line.kind]}
      </span>
      <span className="meridian-visually-hidden" data-copy-excluded="">
        {DIFF_LINE_KIND_LABELS[line.kind]}
      </span>
      <code className="meridian-diff__code" ref={code}>
        {reading.segments.map((segment, segmentIndex) => {
          const start = offset;
          offset += segment.text.length;
          const text = color ? (
            <HighlightedRange
              key={segmentIndex}
              text={segment.text}
              spans={color.spans}
              start={start}
            />
          ) : (
            segment.text
          );
          return segment.changed ? (
            <span key={segmentIndex} className="meridian-diff__segment--changed">
              {text}
            </span>
          ) : (
            text
          );
        })}
      </code>
    </>
  );
}
