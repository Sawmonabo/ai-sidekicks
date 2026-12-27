import { useCallback, useEffect, useLayoutEffect, useRef } from "react";
import { useBrowserBack } from "./useBrowserBack.js";
import {
  INLINE_CONFIRM_ATTRIBUTE,
  isPlainEscape,
  isVisibleKeyTarget,
} from "#renderer/lib/editable-target.js";

/** What an inline confirm's group element takes: its ref and its key handler. */
export interface InlineConfirmBinding {
  readonly ref: React.RefObject<HTMLDivElement | null>;
  readonly onKeyDown: (event: React.KeyboardEvent) => void;
}

/** Which of the confirm's enabled buttons takes focus when it opens. */
export type InlineConfirmFocus = "first-button" | "last-button";

/**
 * A confirm drawn in place of the control that opened it. It takes focus when it opens, on its
 * first enabled button unless `focusOn` names its last, so the next key reaches it; Escape closes
 * it as its `Cancel` does, first in the screen's Escape order, and nothing behind it hears that
 * press.
 */
export function useInlineConfirm(
  onCancel: () => void,
  focusOn: InlineConfirmFocus = "first-button",
): InlineConfirmBinding {
  const ref = useRef<HTMLDivElement>(null);
  useBrowserBack("list", () => (isVisibleKeyTarget(ref.current) ? onCancel : undefined));
  useLayoutEffect(() => {
    const group = ref.current;
    group?.setAttribute(INLINE_CONFIRM_ATTRIBUTE, "");
    return () => group?.removeAttribute(INLINE_CONFIRM_ATTRIBUTE);
  }, []);
  useEffect(() => {
    const buttons = ref.current?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)");
    const target = focusOn === "first-button" ? buttons?.[0] : buttons?.[buttons.length - 1];
    target?.focus();
  }, [focusOn]);
  const onKeyDown = useCallback(
    (event: React.KeyboardEvent) => {
      if (event.defaultPrevented || !isPlainEscape(event.nativeEvent)) {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      if (!event.repeat) onCancel();
    },
    [onCancel],
  );
  return { ref, onKeyDown };
}
