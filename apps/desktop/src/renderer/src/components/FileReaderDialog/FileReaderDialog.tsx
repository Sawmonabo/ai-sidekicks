import "./FileReaderDialog.css";

import { useLayoutEffect, useRef, type ReactNode, type RefObject } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { isUnclaimedEscape } from "#renderer/lib/editable-target.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";

/** Cover only the conversation while the person reads this file. Side panes stay usable. */
export function FileReaderDialog({
  name,
  children,
  plan,
  close,
  restoreFocus,
  canRestoreFocus,
}: FileReaderDialogProps): React.JSX.Element {
  const owner = useOwnerWindow();
  const scrim = useRef<HTMLDivElement>(null);
  const dismiss = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    const layer = scrim.current;
    if (layer === null) return;
    const opener = owner.document.activeElement;
    const escape = (event: KeyboardEvent): void => {
      if (!isUnclaimedEscape(event)) return;
      event.preventDefault();
      event.stopPropagation();
      close();
    };
    owner.addEventListener("keydown", escape, true);
    dismiss.current?.focus({ preventScroll: true });
    const covered = Array.from(layer.parentElement?.children ?? []).filter(
      (child) => child !== layer && !child.hasAttribute("inert"),
    );
    for (const child of covered) child.setAttribute("inert", "");
    return () => {
      owner.removeEventListener("keydown", escape, true);
      for (const child of covered) child.removeAttribute("inert");
      if (canRestoreFocus?.current !== false && layer.contains(owner.document.activeElement)) {
        if (restoreFocus !== undefined) restoreFocus();
        else if (opener?.isConnected && "focus" in opener && typeof opener.focus === "function") {
          opener.focus({ preventScroll: true });
        }
      }
    };
  }, [owner, close, restoreFocus, canRestoreFocus]);

  return (
    <div
      className="meridian-reader"
      ref={scrim}
      onPointerDown={(event) => {
        if (event.target === event.currentTarget && event.button === 0) {
          event.preventDefault();
          close();
        }
      }}
    >
      <section
        role="dialog"
        aria-label={name}
        className="meridian-reader__sheet"
        data-plan={plan === true}
      >
        <button
          type="button"
          aria-label="Close"
          ref={dismiss}
          className="meridian-reader__close"
          onClick={close}
        >
          <Glyph name="close" size={GLYPH_SIZE_CHROME} />
        </button>
        {children}
      </section>
    </div>
  );
}

interface FileReaderDialogProps {
  readonly name: string;
  readonly children: ReactNode;
  readonly plan?: boolean | undefined;
  readonly close: () => void;
  readonly restoreFocus?: (() => void) | undefined;
  readonly canRestoreFocus?: RefObject<boolean>;
}
