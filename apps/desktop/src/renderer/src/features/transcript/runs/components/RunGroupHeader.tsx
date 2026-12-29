import "./RunGroupHeader.css";

import { Fragment, useContext } from "react";
import {
  TranscriptBodyViewportContext,
  type TranscriptBodyViewport,
} from "#renderer/components/TranscriptBodyViewport/context.js";
import { prefersReducedMotion } from "#renderer/lib/reduced-motion.js";
import { announceScriptedMotion } from "#renderer/lib/scripted-motion.js";
import { CHROME_SETTLE_EASING, MOTION_DURATIONS_MS } from "#renderer/styles/motion.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { describeRowKind, toolMark } from "../../rows/kind.js";
import { toolDisplayName } from "#renderer/lib/tool-labels.js";
import { type RunGroup } from "../groups.js";
import { runGroupHeadingOf } from "../heading.js";

/** One run's stretch of calls and the session's fold control for it. */
export interface RunGroupHeaderProps {
  readonly runGroup: RunGroup;
  readonly isOpen: boolean;
  readonly onToggle: (runGroupKey: string) => void;
}

/** The counts, failures and running call stay visible when the reader folds the group. */
export function RunGroupHeader(props: RunGroupHeaderProps): React.JSX.Element {
  const viewport = useContext(TranscriptBodyViewportContext);
  const heading = runGroupHeadingOf(props.runGroup);
  return (
    <div className="meridian-run-group-header">
      <button
        type="button"
        className="meridian-disclosure-trigger meridian-run-group-header__disclosure"
        aria-expanded={props.isOpen}
        onClick={(event) => {
          turnDisclosure(event.currentTarget, viewport, props.runGroup.key, props.isOpen);
          props.onToggle(props.runGroup.key);
        }}
      >
        <Glyph name="chevron-right" />
        <span className="meridian-transcript-run-counts">
          {heading.tools.map((tool, index) => {
            const mark = toolMark(tool);
            return (
              <Fragment key={tool.key}>
                {index === 0 ? null : " · "}
                <span className="meridian-transcript-run-tool" style={{ color: mark.color }}>
                  <Glyph name={mark.glyph} />
                  <span>{toolDisplayName(tool)}</span> <DerivedFigure text={tool.count} />
                </span>
              </Fragment>
            );
          })}
          {heading.notifications === undefined ? null : (
            <>
              {heading.tools.length > 0 ? " · " : null}
              {heading.notifications}
            </>
          )}
          {heading.thinking === undefined ? null : (
            <>
              {heading.tools.length > 0 || heading.notifications !== undefined ? " · " : null}
              <span className="meridian-transcript-run-tool">
                <Glyph name={describeRowKind("thinking").glyph} />
                <span>Thinking</span> <DerivedFigure text={heading.thinking} />
              </span>
            </>
          )}
          {heading.failed === undefined ? null : (
            <>
              {" · "}
              <span className="meridian-transcript-run-failed">
                <Glyph name="alert" />
                {heading.failed}
              </span>
            </>
          )}
          {heading.childStatus === undefined ? null : ` · ${heading.childStatus}`}
        </span>
        {heading.running === undefined ? null : (
          <span className="meridian-transcript-run-running">
            {" · "}
            <StatusDot state="running" />
            running{" "}
            <HoverLabel text={heading.running} textRole="visible-text">
              <span className="meridian-transcript-run-subject">{heading.running}</span>
            </HoverLabel>
          </span>
        )}
      </button>
    </div>
  );
}

/** Animate only this press. A virtualized remount, a Find step or a bulk fold has no motion. */
function turnDisclosure(
  button: HTMLButtonElement,
  viewport: TranscriptBodyViewport | undefined,
  key: string,
  wasOpen: boolean,
): void {
  const view = button.ownerDocument.defaultView;
  const mark = button.firstElementChild;
  const geometry = viewport?.scrollController.geometry;
  if (
    !view ||
    !mark ||
    typeof mark.animate !== "function" ||
    !viewport ||
    !geometry ||
    view.document.hidden ||
    prefersReducedMotion(view)
  )
    return;
  const start = viewport.rowStartPx(key);
  const end = viewport.rowEndPx(key);
  if (
    start === undefined ||
    end === undefined ||
    end <= geometry.scrollTop ||
    start >= geometry.scrollTop + geometry.viewportHeight
  )
    return;
  const angle = wasOpen ? "90deg" : "0deg";
  mark.animate([{ rotate: angle }, { rotate: wasOpen ? "0deg" : "90deg" }], {
    duration: MOTION_DURATIONS_MS["motion-quick"],
    easing: CHROME_SETTLE_EASING,
  });
  announceScriptedMotion(mark);
}
