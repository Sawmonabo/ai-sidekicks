import { useState } from "react";
import type { ProjectSessionTally } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { drawnSessionActivityOf, sessionRowAge } from "../rows/list-row.js";
import type { sessionDirectoryRows } from "../rows/session-directory-rows.js";
import { SessionRow } from "./SessionRow.js";

/** A list of session rows and any subgroups above them. A folded list keeps its current row. */
export function SessionRowGroup(props: {
  readonly label: string;
  readonly rows: readonly SessionListEntry[];
  readonly onOpen: (sessionId: string) => void;
  readonly current: string | undefined;
  readonly nowMilliseconds: number;
  readonly initiallyFolded?: boolean;
  readonly tally?: ProjectSessionTally;
  readonly groups?: ReturnType<typeof sessionDirectoryRows>["projects"][number]["groups"];
}): React.JSX.Element {
  const { nowMilliseconds, rows, label, tally, groups, current, onOpen } = props;
  const [isFolded, setFolded] = useState(props.initiallyFolded ?? false);
  let visible = rows;
  if (isFolded) {
    const isSelected = (row: SessionListEntry): boolean => row.sessionId === current;
    let selected = rows.find(isSelected);
    if (selected === undefined && groups !== undefined && current !== undefined) {
      for (const group of groups.values()) {
        selected = group.rows.find(isSelected);
        if (selected !== undefined) {
          break;
        }
      }
    }
    visible = selected === undefined ? [] : [selected];
  }
  return (
    <div className="meridian-session-list__group">
      {props.initiallyFolded === undefined ? null : (
        <button
          className="meridian-session-list__fold"
          type="button"
          aria-expanded={!isFolded}
          onClick={() => {
            setFolded(!isFolded);
          }}
        >
          <Glyph name="chevron-right" size={GLYPH_SIZE_CHROME} />
          <HoverLabel text={label} textRole="visible-text">
            <span className="meridian-session-list__name">{label}</span>
          </HoverLabel>
          {tally === undefined
            ? null
            : TALLY_STATES.map((state) =>
                tally[state] === 0 ? null : (
                  <span key={state} className="meridian-session-list__tally">
                    <StatusDot state={state} />
                    <span className="meridian-visually-hidden">{state}</span>
                    {formatCount(tally[state])}
                  </span>
                ),
              )}
        </button>
      )}
      {isFolded || groups === undefined
        ? null
        : Array.from(groups, ([id, group]) => (
            <SessionRowGroup
              key={id}
              label={`${group.name} · ${formatCount(group.rows.length)}`}
              initiallyFolded={false}
              rows={group.rows}
              current={current}
              onOpen={onOpen}
              nowMilliseconds={nowMilliseconds}
            />
          ))}
      {visible.length === 0 ? null : (
        <ul className="meridian-session-list__rows" aria-label={label}>
          {visible.map((row) => (
            <li key={row.sessionId}>
              <SessionRow
                row={row}
                isCurrent={current === row.sessionId}
                onOpen={onOpen}
                age={sessionRowAge(row, nowMilliseconds)}
                activity={drawnSessionActivityOf(row, nowMilliseconds)}
              />
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

const TALLY_STATES = ["running", "waiting", "done"] as const;
