import { isElement } from "@floating-ui/utils/dom";
import { useCallback, useContext, useMemo, useState } from "react";
import {
  ViewDismissals,
  ViewDismissalsContext,
  type DismissalView,
} from "#renderer/hooks/useViewDismissal.js";
import {
  hasKeyboardOverlay,
  isInlineConfirmTarget,
  isPlainEscape,
  isTerminalTarget,
  isTextEntryTarget,
} from "#renderer/lib/editable-target.js";
import { keybindingOverrides } from "../overrides/store.js";
import { useLocalKeybinding } from "./useLocalKeybinding.js";

/** Find keeps its own binding. Rebinding Interrupt moves only the final step after dismissal. */
export function useSessionDismissals(root: DismissalView["root"]): SessionDismissals {
  const [dismissals] = useState(() => new ViewDismissals());
  const view = useMemo(() => ({ root, dismissals }), [root, dismissals]);
  const closeFind = useLocalKeybinding("transcript.closeFind");
  const send = useLocalKeybinding("composer.send");
  const onKeyDownCapture: React.KeyboardEventHandler<HTMLElement> = (event) => {
    const key = event.nativeEvent;
    const escape = isPlainEscape(key);
    const close = closeFind(key);
    if (
      (!escape && !close) ||
      keybindingOverrides.snapshot.recording ||
      isTerminalTarget(key.target) ||
      isInlineConfirmTarget(key.target) ||
      !belongsToView(view, key) ||
      hasKeyboardOverlay(event.currentTarget.ownerDocument)
    )
      return;
    const pending = dismissals.first(key);
    if (!pending) return;
    if (pending.step === "find") {
      // Close find and Send can share a chord because their focused fields are disjoint.
      if (close && send(key) && isTextEntryTarget(key.target)) return;
    } else if (!escape) return;
    // A cleared or changed Close find must not let Escape through to rewind or interrupt.
    event.preventDefault();
    event.stopPropagation();
    if (!event.repeat && (pending.step !== "find" || close)) pending.dismiss();
  };
  return { view, onKeyDownCapture };
}

/** A rebound shortcut still yields while a control awaits a different or cleared dismissal. */
export function useCanInterrupt(): (event: KeyboardEvent, document: Document) => boolean {
  const view = useContext(ViewDismissalsContext);
  return useCallback(
    (event, document) =>
      !hasKeyboardOverlay(document) &&
      !isInlineConfirmTarget(event.target) &&
      (!view || (belongsToView(view, event) && !view.dismissals.first(event))),
    [view],
  );
}

interface SessionDismissals {
  readonly view: DismissalView;
  readonly onKeyDownCapture: React.KeyboardEventHandler<HTMLElement>;
}

function belongsToView(view: DismissalView, event: KeyboardEvent): boolean {
  return isElement(event.target) && view.root.current?.contains(event.target) === true;
}
