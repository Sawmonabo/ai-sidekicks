// Whose keystroke is it, the widget's or the app's? Callers ask four versions:
//
//   - The keybinding table asks the narrow one, per binding: is text being typed? "Open the
//     palette" must work while composing a message and "delete the selected row" must not
//     (`isTextEntryTarget`).
//   - It asks first whether the press comes out of a terminal, where the program reads every key
//     the app does not derive a terminal key for (`isTerminalTarget`).
//   - The pane layout asks the wide one: does the focused widget own its arrow keys? On macOS
//     Option+Arrow moves the caret by word, so a pane chord firing inside a find field would
//     rearrange the pane. Comboboxes and listboxes own their arrows too (`isEditableTarget`).
//   - A screen's Escape asks whether a widget it passed through already took it
//     (`isUnclaimedEscape`).
//
// The wide answer is the narrow one plus an ancestor walk, because events from a
// `role="textbox"` div, a listbox option or a combobox input fire on a descendant;
// `isContentEditable` inherits down a subtree but an ARIA role does not. Every window's element is
// its own document's, so the element tests ask each node's own window rather than this one's.

import { isElement, isHTMLElement } from "@floating-ui/utils/dom";

/** `<input>` types that are controls rather than text entry; a chord still reaches them. */
const NON_TEXT_INPUT_TYPES: readonly string[] = [
  "button",
  "checkbox",
  "color",
  "file",
  "image",
  "radio",
  "range",
  "reset",
  "submit",
];

/**
 * The ARIA roles whose widget owns keys an app chord would otherwise take: text entry, a
 * combobox, and a listbox that navigates by arrow keys. A selector so the ancestor test is one
 * `closest` call.
 */
const EDITABLE_ROLE_SELECTOR =
  '[role="textbox"],[role="searchbox"],[role="combobox"],[role="listbox"]';

/**
 * Is this event coming out of a text field?
 *
 * `isContentEditable` covers the composer and rich editors, the tag check native fields; `type`
 * keeps a checkbox out, since no text is typed there.
 */
export function isTextEntryTarget(target: EventTarget | null): boolean {
  if (!isHTMLElement(target)) {
    return false;
  }
  if (target.isContentEditable) {
    return true;
  }
  const tagName = target.tagName;
  if (tagName === "TEXTAREA" || tagName === "SELECT") {
    return true;
  }
  if (tagName !== "INPUT") {
    return false;
  }
  const inputType = target.getAttribute("type")?.toLowerCase() ?? "text";
  return !NON_TEXT_INPUT_TYPES.includes(inputType);
}

/** Native fields and editable documents own their selected text even before selectionchange. */
export function hasSelectedInputText(target: Element | null): boolean {
  if (!isHTMLElement(target)) return false;
  const document = target.ownerDocument;
  const view = document.defaultView;
  if (
    view &&
    (target instanceof view.HTMLInputElement || target instanceof view.HTMLTextAreaElement)
  ) {
    // Number and email inputs support native Copy without exposing a selection range.
    return target.selectionStart === null
      ? isTextEntryTarget(target)
      : target.selectionStart !== target.selectionEnd;
  }
  const selection = document.getSelection();
  return (
    target.isContentEditable &&
    selection?.isCollapsed === false &&
    target.contains(selection.anchorNode)
  );
}

/**
 * Is this event coming out of a terminal? The terminal emulator's root carries the `xterm` class,
 * and its keys come from a hidden text field inside it, which is no text entry of the app's.
 */
export function isTerminalTarget(target: EventTarget | null): boolean {
  return isElement(target) && target.closest(".xterm") !== null;
}

/** Controls in a covered conversation or behind a full-width pane stay mounted. */
export function isVisibleKeyTarget(element: Element | null | undefined): boolean {
  return (
    element?.isConnected === true &&
    !element.closest("[hidden],[inert]") &&
    element.checkVisibility?.({ visibilityProperty: true }) !== false
  );
}

/** A non-modal reader belongs to its own view. A window overlay owns the whole window. */
export function hasKeyboardOverlay(document: Document): boolean {
  const overlays = document.querySelectorAll(
    '[role="dialog"]:not([aria-modal="false"]),[role="alertdialog"],[role="menu"]',
  );
  return [...overlays].some(isVisibleKeyTarget);
}

/** A confirmation keeps its own Escape after the focused input has had its turn. */
export const INLINE_CONFIRM_ATTRIBUTE = "data-inline-confirm";

export function isInlineConfirmTarget(target: EventTarget | null): boolean {
  return isElement(target) && target.closest(`[${INLINE_CONFIRM_ATTRIBUTE}]`) !== null;
}

/**
 * Does the widget this event came from own its own keys?
 *
 * True for every text-entry target and for anything inside a widget whose ARIA role takes the
 * arrow keys. A view that binds a bare modifier chord asks this before acting.
 */
export function isEditableTarget(target: EventTarget | null): boolean {
  if (isTextEntryTarget(target)) {
    return true;
  }
  if (!isElement(target)) {
    return false;
  }
  return target.closest(EDITABLE_ROLE_SELECTOR) !== null;
}

/** After focused controls and shortcuts have had the press, can typing move to a draft? */
export function isUnclaimedPrintable(event: KeyboardEvent): boolean {
  const { target } = event;
  if (
    event.defaultPrevented ||
    event.isComposing ||
    event.repeat ||
    event.ctrlKey ||
    event.altKey ||
    event.shiftKey ||
    event.metaKey ||
    event.getModifierState("AltGraph") ||
    !/^[^\p{C}]$/u.test(event.key) ||
    !isHTMLElement(target) ||
    target !== target.ownerDocument.activeElement ||
    isEditableTarget(target) ||
    isTerminalTarget(target) ||
    isInlineConfirmTarget(target) ||
    target.closest('input,[role="application"]') ||
    (event.key === " " &&
      target.closest('button,summary,[role="button"],[role="checkbox"],[role="switch"]'))
  )
    return false;
  const document = target.ownerDocument;
  return (
    !hasKeyboardOverlay(document) &&
    ![...document.querySelectorAll('[role="listbox"],[role="dialog"][aria-modal="false"]')].some(
      isVisibleKeyTarget,
    )
  );
}

/**
 * Whether an Escape is still the screen's: no widget it passed through claimed it. A disabled
 * control kept focusable cancels every key but Tab so none can press it, and that cancel claims
 * no Escape.
 */
export function isUnclaimedEscape(
  event: Pick<KeyboardEvent, "key" | "defaultPrevented"> & { readonly target: EventTarget | null },
): boolean {
  return (
    event.key === "Escape" &&
    (!event.defaultPrevented ||
      (isElement(event.target) && event.target.getAttribute("aria-disabled") === "true"))
  );
}

/** A dismissal takes a single bare Escape outside text composition. */
export function isPlainEscape(event: KeyboardEvent): boolean {
  return (
    !event.isComposing &&
    !event.metaKey &&
    !event.ctrlKey &&
    !event.shiftKey &&
    !event.altKey &&
    isUnclaimedEscape(event)
  );
}
