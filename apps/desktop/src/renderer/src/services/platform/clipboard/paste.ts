import { isHTMLElement } from "@floating-ui/utils/dom";

import type { PlatformBridge } from "../bridge.js";

/** Paste only into the field where the person pressed, even when a pending copy delayed it. */
export async function pasteInWindow(
  bridge: PlatformBridge,
  windowId: string,
  field: Element | null,
): Promise<boolean> {
  if (!field?.isConnected) return false;
  if (field.ownerDocument.activeElement !== field && isHTMLElement(field)) field.focus();
  if (field.ownerDocument.activeElement !== field) return false;
  await bridge.window.paste(windowId);
  return true;
}
