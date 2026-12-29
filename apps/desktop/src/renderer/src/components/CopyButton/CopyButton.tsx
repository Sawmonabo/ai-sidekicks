import { Glyph } from "../Glyph/Glyph.js";

/** The same outcome ends a button press, a menu action and a keyboard copy. */
export const COPY_OUTCOME_WORDS = {
  copied: "Copied",
  failed: "Couldn't copy",
} as const;

/** Where a copy control stands: at rest, or showing how its last press ended. */
export type ClipboardCopyStatus = "rest" | keyof typeof COPY_OUTCOME_WORDS;

/** A copy control's state and the press that changes it. */
export interface ClipboardCopy {
  readonly status: ClipboardCopyStatus;
  readonly copy: () => void;
}

/** A quiet word, an accent link or a labeled glyph with an optional button outline. */
export type CopyButtonLook = "trigger" | "link" | "action" | "outline";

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
      {props.look === "action" || props.look === "outline" ? <Glyph name="copy" /> : null}
      {status === "rest" ? props.label : COPY_OUTCOME_WORDS[status]}
    </button>
  );
}

const COPY_BUTTON_CLASSES: Readonly<Record<CopyButtonLook, string>> = {
  trigger: "meridian-disclosure-trigger",
  link: "meridian-link-button",
  action: "meridian-icon-action",
  outline: "meridian-action-button meridian-action-button--compact meridian-action-button--outline",
};
