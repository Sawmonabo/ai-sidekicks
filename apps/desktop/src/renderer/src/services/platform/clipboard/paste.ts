import { isHTMLElement } from "@floating-ui/utils/dom";

import { isTextEntryTarget, isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import type { ClipboardContent } from "#shared/preload-api.js";
import type { PlatformBridge } from "../bridge.js";

/** Request the terminal's normal platform paste into its active input. */
export async function pasteInWindow(
  bridge: PlatformBridge,
  windowId: string,
  field: Element | null,
): Promise<void> {
  if (!focusField(field)) return;
  const copies = bridge.pendingClipboardCopies;
  if (!copies.isPending) {
    if (bridge.window.paste) await bridge.window.paste(windowId);
    else if (
      !("readClipboardText" in bridge.native) ||
      !deliverHeldPaste(field, { text: await bridge.native.readClipboardText() })
    )
      throw new Error("The clipboard could not be pasted.");
    return;
  }
  const settled = await copies.settled();
  if (!settled || typeof settled === "string" || !deliverHeldPaste(field, settled)) {
    throw new Error("The pending copy could not be pasted.");
  }
}

/**
 * The text and files delivered on a real paste press. Keep these only while waiting
 * in case the selection proves empty and the app makes no copy at all.
 */
export function pressedPaste(data: DataTransfer | null): DataTransfer {
  const kept = new DataTransfer();
  if (data) {
    for (const type of ["text/plain", "text/html"]) {
      const text = data.getData(type);
      if (text) kept.setData(type, text);
    }
    for (const file of data.files) kept.items.add(file);
  }
  return kept;
}

/**
 * Deliver a held paste to exactly its original field. Application handlers take the same
 * event as an ordinary paste, including terminal wrapping and attachment staging. No
 * delayed native command can target a different field after the press.
 */
export function deliverHeldPaste(
  field: Element | null,
  content: ClipboardContent | DataTransfer,
): boolean {
  if (!focusField(field)) return false;
  const document = field.ownerDocument;
  const transfer = content instanceof DataTransfer ? content : transferOf(content);
  const event = new ClipboardEvent("paste", {
    bubbles: true,
    cancelable: true,
    clipboardData: transfer,
  });
  if (!field.dispatchEvent(event)) return true;
  if (document.activeElement !== field || !field.isConnected || !isTextEntryTarget(field)) {
    return false;
  }
  const text = transfer.getData("text/plain");
  if (!text) return false;
  // Chromium's synchronous edit preserves native undo, filtering and input events.
  if (document.execCommand) return document.execCommand("insertText", false, text);
  const view = document.defaultView;
  if (
    !view ||
    !(field instanceof view.HTMLTextAreaElement || field instanceof view.HTMLInputElement) ||
    field.readOnly ||
    field.disabled ||
    field.selectionStart === null ||
    field.selectionEnd === null
  )
    return false;
  field.setRangeText(text, field.selectionStart, field.selectionEnd, "end");
  field.dispatchEvent(
    new view.InputEvent("input", { bubbles: true, inputType: "insertFromPaste" }),
  );
  return true;
}

function focusField(field: Element | null): field is HTMLElement {
  if (!isHTMLElement(field) || !isVisibleKeyTarget(field)) return false;
  if (field.ownerDocument.activeElement !== field) field.focus();
  return field.ownerDocument.activeElement === field;
}

function transferOf(content: ClipboardContent): DataTransfer {
  const data = new DataTransfer();
  if ("png" in content) {
    data.items.add(new File([content.png], "image.png", { type: "image/png" }));
  } else {
    data.setData("text/plain", content.text);
    if (content.html !== undefined) data.setData("text/html", content.html);
  }
  return data;
}
