import { createPortal } from "react-dom";

import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { SOFT_KEYS, type SoftKeysState } from "../hooks/useSoftKeys.js";

import "./SoftKeys.css";

/** Reserve space for the prompt but keep the keys at the keyboard, even in a split terminal. */
export function SoftKeys({ keys }: { readonly keys: SoftKeysState }): React.JSX.Element {
  const owner = useOwnerWindow();
  return (
    <>
      <div className="meridian-terminal-soft-keys__space" aria-hidden="true" />
      {createPortal(
        <div className="meridian-terminal-soft-keys" role="group" aria-label="Terminal keys">
          {SOFT_KEYS.map((key) => (
            <button
              type="button"
              key={key.label}
              className="meridian-terminal-soft-keys__key meridian-action-button meridian-action-button--raised"
              aria-label={key.name}
              aria-pressed={"modifier" in key ? keys.selected[key.label] : undefined}
              tabIndex={-1}
              onPointerDown={(event) => event.preventDefault()}
              onClick={() => keys.press(key)}
            >
              {key.label}
            </button>
          ))}
        </div>,
        owner.document.body,
      )}
    </>
  );
}
