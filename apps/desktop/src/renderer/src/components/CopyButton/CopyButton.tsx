import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { Glyph } from "../Glyph/Glyph.js";

/** Where a copy control stands: at rest, or showing how its last press ended. */
export type ClipboardCopyStatus = "rest" | "copied" | "failed";

/** A copy control's state and the press that changes it. */
export interface ClipboardCopy {
  readonly status: ClipboardCopyStatus;
  readonly copy: () => void;
}

/** A quiet word, an accent link or a labeled glyph beside other actions. */
export type CopyButtonLook = "trigger" | "link" | "action";

/** What one Copy control says at rest, the copy it presses, and how it is drawn. */
export interface CopyButtonProps {
  /** What the control reads at rest, such as `Copy` or `Copy as JSON`. */
  readonly label: string;
  readonly clipboardCopy: ClipboardCopy;
  /** The quiet trigger where absent. */
  readonly look?: CopyButtonLook;
}

/**
 * A Copy control. The outcome is reported on the control itself, then the control returns to
 * rest.
 */
export function CopyButton(props: CopyButtonProps): React.JSX.Element {
  const { status, copy } = props.clipboardCopy;
  return (
    <button type="button" className={COPY_BUTTON_CLASSES[props.look ?? "trigger"]} onClick={copy}>
      {props.look === "action" ? <Glyph name="copy" size={GLYPH_SIZE_ROW} /> : null}
      {status === "rest" ? props.label : OUTCOME_LABELS[status]}
    </button>
  );
}

const COPY_BUTTON_CLASSES: Readonly<Record<CopyButtonLook, string>> = {
  trigger: "meridian-disclosure-trigger",
  link: "meridian-link-button",
  action: "meridian-icon-action",
};

const OUTCOME_LABELS: Readonly<Record<Exclude<ClipboardCopyStatus, "rest">, string>> = {
  copied: "Copied",
  failed: "Couldn't copy",
};
