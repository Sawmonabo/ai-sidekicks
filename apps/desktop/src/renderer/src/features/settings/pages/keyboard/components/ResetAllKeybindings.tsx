import type { ReactNode } from "react";

import { formatCount } from "#renderer/lib/wire/figures.js";
import { describeShippedChords } from "./KeybindingRowBody.js";
import type { KeybindingRow } from "../keybinding-map.js";

/** Props for {@link ResetAllKeybindings}. */
export interface ResetAllKeybindingsProps {
  /** Every row whose chord is a person's rather than the app's. */
  readonly changedRows: readonly KeybindingRow[];
  readonly canEdit: boolean;
  readonly onResetAll: () => void;
}

/** Names what a bulk reset restores and replaces the button when nothing has changed. */
export function ResetAllKeybindings(props: ResetAllKeybindingsProps): ReactNode {
  const count = props.changedRows.length;
  const label = `Reset all ${formatCount(count)} changed ${count === 1 ? "shortcut" : "shortcuts"}`;
  return (
    <div className="meridian-keymap__reset-all">
      {count === 0 ? (
        props.canEdit && (
          <p className="meridian-keymap__empty">Every chord is the one the app ships.</p>
        )
      ) : (
        <button
          type="button"
          disabled={!props.canEdit}
          className="meridian-action-button meridian-settings-page__action"
          aria-label={`${label} to the ones the app ships: ${props.changedRows
            .map((row) => `${row.title} to ${describeShippedChords(row.shippedChords)}`)
            .join("; ")}`}
          onClick={props.onResetAll}
        >
          {label}
        </button>
      )}
    </div>
  );
}
