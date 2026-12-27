import type { ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";

/** Focus Cancel on opening so a second Enter cannot confirm a deletion. */
export function DeleteConfirm(props: {
  readonly words: string;
  readonly verb: string;
  readonly children?: ReactNode;
  readonly pending?: boolean;
  readonly disabled?: boolean;
  readonly onConfirm: () => void;
  readonly onCancel: () => void;
}): ReactNode {
  const confirm = useInlineConfirm(() => {
    if (!props.pending) props.onCancel();
  });
  return (
    <div
      {...confirm}
      role="group"
      aria-label={props.verb}
      className="meridian-settings-page__state"
    >
      <AnnouncedLine element="p" words={props.words} politeness="polite" />
      {props.children}
      <div className="meridian-settings-page__actions">
        <button
          className="meridian-settings-page__action meridian-action-button"
          type="button"
          disabled={props.pending}
          onClick={props.onCancel}
        >
          Cancel
        </button>
        <button
          className={
            "meridian-settings-page__action meridian-action-button " +
            "meridian-settings-page__action--destructive"
          }
          type="button"
          disabled={props.pending || props.disabled}
          onClick={props.onConfirm}
        >
          {props.verb}
        </button>
      </div>
    </div>
  );
}
