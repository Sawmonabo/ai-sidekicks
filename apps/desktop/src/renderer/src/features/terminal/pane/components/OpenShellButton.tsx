// The `+` that opens another shell: at the tab strip's end, and under `No active terminal` once
// the last tab is closed, where it takes the focus when this pane closed that tab.

import { useEffect, useRef } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import type { TakeShellFocus } from "../hooks/useShellFocus.js";

/** What pressing the `+` does, and whether it takes the focus as it appears. */
export interface OpenShellButtonProps {
  readonly onOpen: () => void;
  readonly takeFocus?: TakeShellFocus | undefined;
}

/** The `+` that opens another shell for the session. */
export function OpenShellButton(props: OpenShellButtonProps): React.JSX.Element {
  const button = useRef<HTMLButtonElement>(null);
  const { takeFocus } = props;
  useEffect(() => {
    if (takeFocus?.()) button.current?.focus();
  }, [takeFocus]);
  return (
    <button
      type="button"
      className="meridian-terminal-pane__open-shell"
      aria-label="New terminal"
      ref={button}
      onClick={props.onOpen}
    >
      <Glyph name="plus" />
    </button>
  );
}
