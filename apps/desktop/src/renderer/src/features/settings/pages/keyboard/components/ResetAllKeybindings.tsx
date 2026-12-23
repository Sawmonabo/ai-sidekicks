import type { ReactNode } from "react";

import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { ChordChoices, describeShippedChords } from "./KeybindingRowBody.js";
import type { KeybindingRow } from "../keybinding-map.js";

/** Props for {@link ResetAllKeybindings}. */
export interface ResetAllKeybindingsProps {
  /** Every row whose chord is a person's rather than the app's. */
  readonly changedRows: readonly KeybindingRow[];
  readonly onResetAll: () => void;
}

/**
 * The bulk reset: what it would restore, then the control that restores it.
 *
 * Renders the "nothing to reset" empty state itself so "is anything changed" is answered in one
 * place.
 */
export function ResetAllKeybindings(props: ResetAllKeybindingsProps): ReactNode {
  if (props.changedRows.length === 0) {
    return (
      <Nothing kind="empty" placement="inline" title="Every chord is the one the app ships." />
    );
  }
  return (
    <div>
      <ul>
        {props.changedRows.map((row) => (
          <li key={row.commandId}>
            <span>{row.title}</span>
            <span>
              {row.shippedChords.length === 0 ? (
                "back to no chord"
              ) : (
                <>
                  back to <ChordChoices chords={row.shippedChords} />
                </>
              )}
            </span>
          </li>
        ))}
      </ul>
      <button
        type="button"
        className={
          "meridian-keymap__reset-all meridian-action-button meridian-action-button--compact"
        }
        aria-label={
          `Reset all ${formatCount(props.changedRows.length)} changed ` +
          `${props.changedRows.length === 1 ? "shortcut" : "shortcuts"} to the ones the app ` +
          `ships: ${props.changedRows
            .map((row) => `${row.title} to ${describeShippedChords(row.shippedChords)}`)
            .join("; ")}`
        }
        onClick={props.onResetAll}
      >
        Reset all {formatCount(props.changedRows.length)} changed{" "}
        {props.changedRows.length === 1 ? "shortcut" : "shortcuts"}
      </button>
    </div>
  );
}
