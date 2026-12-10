import type { ReactNode } from "react";

import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";

/**
 * `Remove`'s confirm, drawn in place of the control: `Remove <server>?`, then `Cancel` and
 * `Remove`. It takes focus on `Cancel`, and Escape cancels it.
 */
export function RemoveServerConfirm(props: {
  readonly serverName: string;
  readonly onCancel: () => void;
  readonly onRemove: () => void;
}): ReactNode {
  const { serverName, onCancel, onRemove } = props;
  const confirm = useInlineConfirm(onCancel);
  return (
    <div
      ref={confirm.ref}
      className="meridian-mcp__confirm"
      role="group"
      aria-label="Remove"
      onKeyDown={confirm.onKeyDown}
    >
      <p className="meridian-mcp__confirm-words">
        Remove <WireFigure value={serverName} />?
      </p>
      <span className="meridian-mcp__add-actions">
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          onClick={onCancel}
        >
          Cancel
        </button>
        <button
          type="button"
          className={
            "meridian-settings-page__action " +
            "meridian-action-button meridian-action-button--destructive"
          }
          onClick={onRemove}
        >
          Remove
        </button>
      </span>
    </div>
  );
}
