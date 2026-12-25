// A paste of the clipboard in a window while a copy of this app's is still being written waits for
// that copy, so it pastes what the person copied last rather than what the clipboard held before.
// The paste is held before any field sees it (the message box, a terminal, any other), and once
// the latest copy settles, its content goes directly to the original field. Focus goes back
// there first if it moved meanwhile.
// A paste whose field is gone, or whose last copy failed, leaving the clipboard as it was before
// that copy, is dropped, never put elsewhere, and recorded in the window's diagnostics; the failed
// copy was already said aloud. A paste with no copy pending goes straight through, and so does
// the one a middle-button release makes where that pastes the primary selection: the browser makes
// it in the same task as the release, after the release's listeners.

import { useEffect } from "react";

import { RealClock } from "#renderer/lib/clock.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { hasSelectedInputText } from "#renderer/lib/editable-target.js";
import { deliverHeldPaste, pressedPaste } from "#renderer/services/platform/clipboard/paste.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { primarySelectionFor } from "#renderer/services/platform/primary-selection/host.js";

/** The `MouseEvent.button` of the middle button. */
const MIDDLE_BUTTON = 1;

/** Holds a clipboard paste in `ownerWindow` while a copy is pending. */
export function useHeldPaste(bridge: PlatformBridge, ownerWindow: Window): void {
  useEffect(() => {
    const copies = bridge.pendingClipboardCopies;
    let active = true;
    const { isPastedByMiddleClick } = primarySelectionFor(bridge);
    // Set by a middle-button release until the task it came in ends.
    let isMiddleClickPasting = false;
    const markMiddleClick = (event: MouseEvent): void => {
      if (event.button !== MIDDLE_BUTTON) {
        return;
      }
      isMiddleClickPasting = true;
      ownerWindow.setTimeout(() => {
        isMiddleClickPasting = false;
      }, 0);
    };
    const dropPaste = (why: string): void => {
      windowDiagnosticCapture.record({
        at: diagnosticStampAt(new RealClock()),
        severity: "warning",
        source: "app/useHeldPaste",
        kind: "held-paste-dropped",
        detail: `Drop a held paste: ${why}.`,
      });
    };
    const holdPaste = (event: ClipboardEvent): void => {
      if (!event.isTrusted || !copies.isPending || isMiddleClickPasting) return;
      const field = ownerWindow.document.activeElement;
      if (!field || (event.target !== field && event.target !== ownerWindow.document.body)) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      const fallback = pressedPaste(event.clipboardData);
      void copies
        .settled()
        .then((outcome) => {
          if (!active) return;
          if (outcome === "failed" || outcome === undefined) {
            dropPaste("the copy it waited for failed");
          } else if (!deliverHeldPaste(field, outcome === "given-up" ? fallback : outcome)) {
            dropPaste("the field it was pressed in could not take the paste");
          }
        })
        .catch((failure: unknown) => {
          recordRejectedRequest("app/useHeldPaste", "held-paste-not-pasted", failure);
        });
    };
    const browserCopy = (event: ClipboardEvent): void => {
      // An intercepted conversation copy has its own pending write. An application
      // filling clipboardData itself or a native Copy/Cut has already taken precedence.
      if (!event.isTrusted) return;
      const document = ownerWindow.document;
      const hasContent = event.defaultPrevented
        ? !!event.clipboardData?.types.length
        : hasSelectedInputText(document.activeElement) ||
          document.getSelection()?.isCollapsed === false;
      if (hasContent) copies.copiedInBrowser();
    };
    // On the window, in the capture phase, so the paste is held before a field's own listener.
    ownerWindow.addEventListener("paste", holdPaste, { capture: true });
    ownerWindow.addEventListener("copy", browserCopy);
    ownerWindow.addEventListener("cut", browserCopy);
    if (isPastedByMiddleClick) {
      ownerWindow.addEventListener("mouseup", markMiddleClick, { capture: true });
    }
    return () => {
      active = false;
      ownerWindow.removeEventListener("copy", browserCopy);
      ownerWindow.removeEventListener("cut", browserCopy);
      ownerWindow.removeEventListener("paste", holdPaste, { capture: true });
      ownerWindow.removeEventListener("mouseup", markMiddleClick, { capture: true });
    };
  }, [bridge, ownerWindow]);
}
