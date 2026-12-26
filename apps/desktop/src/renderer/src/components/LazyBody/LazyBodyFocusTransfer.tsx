import { useMemo } from "react";

import { RevealFocusContext, RevealFocusTransfer } from "./reveal-focus-transfer.js";

/** Scope focus to one frame, including the time before its registered body can mount. */
export function LazyBodyFocusTransfer({
  canRestoreFocus,
  onControlFocus,
  children,
}: {
  readonly canRestoreFocus: boolean;
  readonly onControlFocus: (() => void) | undefined;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  // Changing the focused view or pane ends the old frame's claim, even if the
  // previous element kept DOM focus through a divider press.
  const handoff = useMemo(
    () => new RevealFocusTransfer(canRestoreFocus, onControlFocus),
    [canRestoreFocus, onControlFocus],
  );
  return <RevealFocusContext value={handoff}>{children}</RevealFocusContext>;
}
