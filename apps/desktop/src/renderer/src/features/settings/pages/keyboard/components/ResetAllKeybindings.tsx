import type { ReactNode } from "react";

import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { resetShortcutsControl } from "../controls.js";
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
  const control = resetShortcutsControl(props.changedRows.length);
  return (
    <div
      className="meridian-keymap__reset-all"
      {...(control && !props.canEdit ? settingsControlAnchor(control, "self") : {})}
    >
      {!control ? (
        props.canEdit && (
          <p className="meridian-keymap__empty">Every chord is the one the app ships.</p>
        )
      ) : (
        <button
          {...(props.canEdit ? settingsControlAnchor(control) : {})}
          type="button"
          disabled={!props.canEdit}
          className="meridian-action-button meridian-settings-page__action"
          aria-label={`${control.label} to the ones the app ships: ${props.changedRows
            .map((row) => `${row.title} to ${describeShippedChords(row.shippedChords)}`)
            .join("; ")}`}
          onClick={props.onResetAll}
        >
          {control.label}
        </button>
      )}
    </div>
  );
}
