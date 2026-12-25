import { useEffect } from "react";

import type { ToastQueue } from "#renderer/store/window/toasts.js";
import type { KeptWindowLayout } from "./useKeptWindowLayout.js";

/** The app offers one way back to the kept layout until restored or dismissed. */
export function useSafeStartToast(
  toasts: ToastQueue,
  { isRestoreOffered, isRestoring, restoreFailures, restoreWindows }: KeptWindowLayout,
): void {
  useEffect(() => {
    if (!isRestoreOffered) {
      toasts.withdraw("window-layout");
      return;
    }
    toasts.publish({
      source: "window-layout",
      revision: restoreFailures,
      title: "Couldn't reopen windows",
      detail: restoreFailures ? "Saved layout kept" : "Restarted after repeated problems",
      ink: restoreFailures ? "refused" : "settled",
      leaving: { kind: "close" },
      act: {
        kind: "action",
        label: isRestoring ? "Restoring…" : "Restore windows",
        isBusy: isRestoring,
        onAct: restoreWindows,
      },
    });
  }, [toasts, isRestoreOffered, isRestoring, restoreFailures, restoreWindows]);
}
