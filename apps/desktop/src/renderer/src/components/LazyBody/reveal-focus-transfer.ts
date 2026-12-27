import { isHTMLElement } from "@floating-ui/utils/dom";
import { createContext, type RefCallback } from "react";

/** A focusable frame and its persistent controls share one ref across body replacements. */
export class RevealFocusTransfer {
  #pending: ReservedFocus | undefined;
  #frame: HTMLElement | undefined;
  readonly #canRestoreFocus: boolean;
  public readonly onControlFocus: (() => void) | undefined;

  /** React releases the outgoing frame before removing its DOM and attaches the new one after. */
  public readonly frameRef: RefCallback<HTMLElement> = (frame) => {
    if (!frame || !this.#canRestoreFocus) return;
    this.#frame = frame;
    const pending = this.#pending;
    if (pending) restoreFocus(frame, pending);
    this.#pending = undefined;

    return () => {
      this.#frame = undefined;
      const active = frame.ownerDocument.activeElement;
      if (!isHTMLElement(active) || !frame.contains(active)) return;
      const control = active.dataset["revealControl"];
      if (active !== frame && control === undefined) return;
      const reserved = { element: active, control };
      this.#pending = reserved;
      // If this commit didn't mount a replacement, a later mount has no claim to focus.
      queueMicrotask(() => {
        if (this.#pending === reserved) this.#pending = undefined;
      });
    };
  };

  public constructor(canRestoreFocus = true, onControlFocus?: () => void) {
    this.#canRestoreFocus = canRestoreFocus;
    // Carrying a control through a redraw isn't a new choice by the person.
    if (onControlFocus)
      this.onControlFocus = () => {
        if (!this.#pending) onControlFocus();
      };
  }

  /** The mounted frame while this view and pane can receive deferred focus. */
  public get frame(): HTMLElement | undefined {
    return this.#frame;
  }

  /** The reading-again line can replace just the retry button, leaving the frame mounted. */
  public focusBeforeRetry(button: HTMLButtonElement | null): void {
    if (button && button.ownerDocument.activeElement === button && this.#frame?.contains(button))
      this.#frame.focus({ preventScroll: true });
  }
}

/** The host can reserve its frame before the session or its lazy body has loaded. */
export const RevealFocusContext: React.Context<RevealFocusTransfer | undefined> = createContext<
  RevealFocusTransfer | undefined
>(undefined);

interface ReservedFocus {
  readonly element: HTMLElement;
  readonly control: string | undefined;
}

function restoreFocus(frame: HTMLElement, { element, control }: ReservedFocus): void {
  const { ownerDocument } = frame;
  const active = ownerDocument.activeElement;
  if (
    element.ownerDocument !== ownerDocument ||
    element.isConnected ||
    !frame.isConnected ||
    (active !== null && active !== ownerDocument.body && active !== element)
  )
    return;

  // The heading may acquire its subject on reveal. Its accessible name isn't its identity.
  const target =
    control === undefined
      ? frame
      : [...frame.querySelectorAll<HTMLElement>("[data-reveal-control]")].find(
          (candidate) => candidate.dataset["revealControl"] === control,
        );
  target?.focus({ preventScroll: true });
}
