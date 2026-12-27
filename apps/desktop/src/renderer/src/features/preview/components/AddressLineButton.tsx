// One control in the Preview pane's chrome.

import "./AddressLineButton.css";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import type { GlyphName } from "#renderer/styles/glyphs.js";
import { PageLoadingMark } from "./PageLoadingMark.js";

/**
 * One chrome control. `disabled` and `unavailableReason` come from the view's reported state and
 * are never computed here, so absent state disables the control (an enabled control that cannot
 * act is a lie). A control with a reason is grayed in place yet keeps focus, so its hover label
 * shows the reason, and a press opens that label and reaches nothing else. Glyphs keep the name and tooltip of the act.
 */
export function AddressLineButton(props: {
  readonly label: string;
  readonly loading?: boolean;
  readonly glyph?: GlyphName | undefined;
  readonly pressed?: boolean;
  readonly disabled?: boolean;
  /** Why the control cannot act now; set, it grays the control and labels it with these words. */
  readonly unavailableReason?: string | undefined;
  readonly onActivate: () => void;
}): React.JSX.Element {
  const isUnavailable = props.unavailableReason !== undefined;
  return (
    <HoverLabel
      text={props.unavailableReason ?? (props.glyph === undefined ? undefined : props.label)}
      textRole={isUnavailable ? "description" : "spoken"}
    >
      <button
        type="button"
        className="meridian-preview-action"
        disabled={props.disabled === true}
        aria-disabled={isUnavailable ? true : undefined}
        aria-label={props.label}
        aria-busy={props.loading}
        aria-pressed={props.pressed}
        onClick={isUnavailable ? undefined : props.onActivate}
      >
        {props.loading ? (
          <PageLoadingMark />
        ) : props.glyph === undefined ? (
          props.label
        ) : (
          <Glyph name={props.glyph} />
        )}
      </button>
    </HoverLabel>
  );
}
