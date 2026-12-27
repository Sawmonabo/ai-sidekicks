import { useCallback, useContext, useLayoutEffect, useRef } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { RevealFocusContext } from "#renderer/components/LazyBody/reveal-focus-transfer.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { documentReportsWindowFocus } from "#renderer/store/window/store.js";

/** A tab can take the focus once, even if the shell list beats the open reply or emulator. */
export type TakeShellFocus = () => boolean;

/** Reserve at the press. A later gesture, another window or a change of pane ends the claim. */
export function useShellFocus(sessionId: SessionId): (fromFrame?: boolean) => TakeShellFocus {
  const handoff = useContext(RevealFocusContext);
  const owner = useOwnerWindow();
  const pending = useRef<AbortController | undefined>(undefined);
  const latest = useLatestRef(handoff);
  useLayoutEffect(() => {
    return () => pending.current?.abort();
  }, [sessionId, handoff, owner]);

  return useCallback(
    (fromFrame = false) => {
      pending.current?.abort();
      const press = new AbortController();
      pending.current = press;
      const cancel = (): void => press.abort();
      const options = { capture: true, signal: press.signal };
      owner.addEventListener("pointerdown", cancel, options);
      owner.addEventListener("keydown", cancel, options);
      owner.addEventListener("blur", cancel, { signal: press.signal });
      return () => {
        if (press.signal.aborted) return false;
        cancel();
        const frame = latest.current?.frame;
        const { document } = owner;
        const active = document.activeElement;
        return (
          !!frame &&
          isVisibleKeyTarget(frame) &&
          documentReportsWindowFocus(document) &&
          (!active ||
            active === document.body ||
            active === frame ||
            (!fromFrame && frame.contains(active)))
        );
      };
    },
    [latest, owner],
  );
}
