import { useId } from "react";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { describeRowKind } from "../kind.js";
import { useDrawnLineCount } from "../hooks/useDrawnLineCount.js";
import { REASONING_TAIL_LINE_COUNT } from "./reasoning-reading.js";

import "./ThinkingRow.css";

/** The same reading, clipped from the top or open in full. A drag keeps the selection. */
export function ThinkingRow(props: {
  readonly children: React.ReactNode;
  readonly isOpened: boolean;
  readonly onToggle: () => void;
}): React.JSX.Element {
  const readingId = useId();
  const { contentRef, lineCount } = useDrawnLineCount(true);
  const hidden = lineCount - REASONING_TAIL_LINE_COUNT;
  const canToggle = hidden > 0 || props.isOpened;
  const verb = (
    <>
      <Glyph name={describeRowKind("thinking").glyph} size={GLYPH_SIZE_CHROME} />
      think
    </>
  );
  return (
    <div
      className="meridian-reasoning-surface"
      onClick={(event) => {
        if (!canToggle || event.currentTarget.ownerDocument.getSelection()?.isCollapsed === false) {
          return;
        }
        if ((event.target as Element).closest("button, a, input") === null) props.onToggle();
      }}
    >
      {canToggle ? (
        <button
          type="button"
          className="meridian-reasoning-surface__verb"
          aria-expanded={props.isOpened}
          aria-controls={readingId}
          aria-label={props.isOpened ? "Collapse reasoning" : "Show reasoning"}
          onClick={props.onToggle}
        >
          {verb}
        </button>
      ) : (
        <span className="meridian-reasoning-surface__verb" data-copy-excluded="">
          {verb}
        </span>
      )}
      <div id={readingId} className="meridian-reasoning-surface__reading">
        {!props.isOpened && hidden > 0 ? (
          <div className="meridian-reasoning-surface__more" data-copy-excluded="">
            {formatCount(hidden)} more {hidden === 1 ? "line" : "lines"}
          </div>
        ) : null}
        <div
          className="meridian-reasoning-surface__tail"
          style={
            props.isOpened || (lineCount > 0 && hidden <= 0)
              ? undefined
              : { maxBlockSize: String(REASONING_TAIL_LINE_COUNT) + "lh" }
          }
        >
          <div ref={contentRef} className="meridian-reasoning-surface__entry">
            {props.children}
          </div>
        </div>
      </div>
    </div>
  );
}
