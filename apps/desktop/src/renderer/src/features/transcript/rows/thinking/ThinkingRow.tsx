import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useDrawnLineCount } from "../hooks/useDrawnLineCount.js";
import { REASONING_TAIL_LINE_COUNT } from "./reasoning-reading.js";

import "./ThinkingRow.css";

/** The same reading, clipped from the top or open in full. A drag keeps the selection. */
export function ThinkingRow(props: {
  readonly children: React.ReactNode;
  readonly isOpened: boolean;
  readonly onToggle: () => void;
}): React.JSX.Element {
  const { contentRef, lineCount } = useDrawnLineCount(true);
  const hidden = lineCount - REASONING_TAIL_LINE_COUNT;
  const canToggle = hidden > 0 || props.isOpened;
  return (
    <div
      className="meridian-reasoning-surface"
      role={canToggle ? "button" : undefined}
      tabIndex={canToggle ? 0 : undefined}
      aria-expanded={canToggle ? props.isOpened : undefined}
      aria-label={
        canToggle ? (props.isOpened ? "Collapse reasoning" : "Show reasoning") : undefined
      }
      onKeyDown={(event) => {
        if (!canToggle || event.target !== event.currentTarget) return;
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          props.onToggle();
        }
      }}
      onClick={(event) => {
        if (!canToggle || event.currentTarget.ownerDocument.getSelection()?.isCollapsed === false) {
          return;
        }
        if ((event.target as Element).closest("button, a, input") === null) props.onToggle();
      }}
    >
      <span className="meridian-reasoning-surface__verb" data-copy-excluded="">
        <Glyph name="dot" /> Thinking
      </span>
      <div className="meridian-reasoning-surface__reading">
        {!props.isOpened && hidden > 0 ? (
          <div className="meridian-reasoning-surface__more" data-copy-excluded="">
            {hidden} more {hidden === 1 ? "line" : "lines"}
          </div>
        ) : null}
        <div
          className="meridian-reasoning-surface__tail"
          style={
            props.isOpened ? undefined : { maxBlockSize: String(REASONING_TAIL_LINE_COUNT) + "lh" }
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
