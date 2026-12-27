import "./RunGroupHeader.css";

import { Fragment } from "react";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { toolMark } from "../../rows/kind.js";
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
  const heading = runGroupHeadingOf(props.runGroup);
  return (
    <div className="meridian-run-group-header">
      <button
        type="button"
        className="meridian-disclosure-trigger meridian-run-group-header__disclosure"
        aria-expanded={props.isOpen}
        onClick={() => props.onToggle(props.runGroup.key)}
      >
        <Glyph name={props.isOpen ? "chevron-down" : "chevron-right"} />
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
          {heading.notifications === undefined ? null : ` · ${heading.notifications}`}
          {heading.failed === undefined ? null : (
            <>
              {" · "}
              <span className="meridian-transcript-run-failed">
                <Glyph name="alert" />
                {heading.failed}
              </span>
            </>
          )}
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
