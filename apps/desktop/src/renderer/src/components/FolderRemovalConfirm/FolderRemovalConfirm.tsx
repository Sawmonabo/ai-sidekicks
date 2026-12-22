import "./FolderRemovalConfirm.css";

import type { ReactNode } from "react";

import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";

/** Confirm a specific removal in place, with Cancel focused until the person chooses otherwise. */
export function FolderRemovalConfirm(props: {
  readonly label: string;
  readonly children: ReactNode;
  readonly pending: boolean;
  readonly onCancel: () => void;
  readonly onConfirm: () => void;
}): ReactNode {
  const cancel = (): void => {
    if (!props.pending) props.onCancel();
  };
  const confirm = useInlineConfirm(cancel);
  return (
    <div role="group" className="meridian-folder-removal" {...confirm}>
      <span>{props.children}</span>
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={props.pending}
        onClick={cancel}
      >
        Cancel
      </button>
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={props.pending}
        onClick={props.onConfirm}
      >
        {props.label}
      </button>
    </div>
  );
}
