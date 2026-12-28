import { useLayoutEffect, useRef } from "react";
import { createPortal } from "react-dom";

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";

import "./SendToDraft.css";

/** The end of a text selection, in CSS pixels from the window's top left. */
export interface SelectionEnd {
  readonly x: number;
  readonly y: number;
}

/** Append the selection as a code block without changing the selection or submitting the draft. */
export function SendToDraft(props: {
  readonly end: SelectionEnd;
  readonly read: () => string | undefined | Promise<string | undefined>;
  readonly append: (text: string) => Promise<void>;
}): React.JSX.Element | null {
  const ownerWindow = useOwnerWindow();
  const readOnly = useConversationLock()?.writer === "readOnly";
  const button = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    const element = button.current;
    if (readOnly || !element) return;
    const place = (): void => {
      const { width, height } = element.getBoundingClientRect();
      const { x, y } = props.end;
      const left = Math.max(0, Math.min(x - width / 2, ownerWindow.innerWidth - width));
      const top = y + height <= ownerWindow.innerHeight ? y : y - 2 * height;
      element.style.left = String(left) + "px";
      element.style.top = `clamp(var(--meridian-visible-top), ${String(top)}px, calc(var(--meridian-visible-top) + var(--meridian-visible-height) - ${String(height)}px))`;
    };
    place();
    const stop = observeElementResize(element, place);
    ownerWindow.addEventListener("resize", place);
    return () => {
      stop();
      ownerWindow.removeEventListener("resize", place);
    };
  }, [props.end, ownerWindow, readOnly]);
  if (readOnly) return null;
  const send = async (): Promise<void> => {
    const text = await props.read();
    if (!text) return;
    // A shell or reply can itself contain fenced code. Never let it close our block.
    let length = 3;
    for (const run of text.matchAll(/`+/g)) length = Math.max(length, run[0].length + 1);
    const fence = "`".repeat(length);
    await props.append(fence + "\n" + text + (text.endsWith("\n") ? "" : "\n") + fence);
  };
  return createPortal(
    <button
      type="button"
      className="meridian-send-to-draft meridian-action-button meridian-action-button--compact meridian-action-button--raised"
      ref={button}
      onMouseDown={(event) => event.preventDefault()}
      onClick={() => void send()}
    >
      Send to draft
    </button>,
    ownerWindow.document.body,
  );
}
