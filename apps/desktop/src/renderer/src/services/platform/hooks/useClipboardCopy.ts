import { useEffect, useRef, useState } from "react";

import type {
  ClipboardCopy,
  ClipboardCopyStatus,
} from "#renderer/components/CopyButton/CopyButton.js";
import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { TRANSIENT_STATUS_DURATION_MS } from "#renderer/lib/transient-status.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import {
  copyOnceBuilt,
  copyReadyContent,
  type PiecedClipboardContent,
  type ReadyClipboardContent,
} from "../clipboard/late-copy.js";
import { useClock } from "./useClock.js";
import { usePlatformBridge } from "./usePlatformBridge.js";

/**
 * Put `content` on the system clipboard through main, in one write of its flavors, and hold the
 * outcome for one transient-status duration. A function is called only when the copy is asked
 * for, for content that costs to build, and may answer later, as a picture's encoding does, any
 * text then held in pieces. Content that answers later, and text too long for one message, is
 * written only while the clipboard holds what it held when the copy was asked for, so a newer
 * copy made meanwhile, in this app or another, stands and this one settles nothing. A refused
 * copy, or content that could not be built, ends as `failed`, which the control says in place,
 * its cause recorded in the window's diagnostics; `onSettled` hears each outcome of a copy whose
 * control is still mounted.
 */
export function useClipboardCopy(
  content: ReadyClipboardContent | (() => ReadyClipboardContent | Promise<PiecedClipboardContent>),
  onSettled?: (outcome: Exclude<ClipboardCopyStatus, "rest">) => void,
): ClipboardCopy {
  const bridge = usePlatformBridge();
  const ownerWindow = useOwnerWindow();
  const clock = useClock();
  const write = async (onReplaced: () => void): Promise<boolean> => {
    const built = typeof content === "function" ? content() : content;
    // Content ready now is written at once; content still being built is written once it is.
    return built instanceof Promise
      ? await copyOnceBuilt(
          bridge,
          ownerWindow,
          async (send) => send(await built),
          undefined,
          undefined,
          onReplaced,
        )
      : await copyReadyContent(bridge, ownerWindow, built, undefined, onReplaced);
  };

  return useClipboardWrite(clock, write, onSettled);
}

/** Keep the same transient outcome for local text copied before a machine is selected. */
export function useClipboardWrite(
  clock: Clock,
  write: (onReplaced: () => void) => Promise<boolean>,
  onSettled?: (outcome: Exclude<ClipboardCopyStatus, "rest">) => void,
): ClipboardCopy {
  const [status, setStatus] = useState<ClipboardCopyStatus>("rest");
  const resetHandle = useRef<ScheduledHandle | undefined>(undefined);
  const mounted = useRef(true);
  const latest = useRef(0);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      if (resetHandle.current !== undefined) {
        clock.cancel(resetHandle.current);
        resetHandle.current = undefined;
      }
    };
  }, [clock]);

  // A row scrolled out of the window unmounts while its copy is in flight, so an
  // outcome that lands after that sets nothing and arms nothing.
  const settle = (outcome: Exclude<ClipboardCopyStatus, "rest">): void => {
    if (!mounted.current) {
      return;
    }
    if (resetHandle.current !== undefined) {
      clock.cancel(resetHandle.current);
    }
    setStatus(outcome);
    onSettled?.(outcome);
    resetHandle.current = clock.scheduleTimeout(() => {
      resetHandle.current = undefined;
      setStatus("rest");
    }, TRANSIENT_STATUS_DURATION_MS);
  };

  const copy = (): void => {
    const press = ++latest.current;
    write(() => {
      if (latest.current === press) latest.current += 1;
    }).then(
      (isWritten) => {
        if (isWritten && latest.current === press) {
          settle("copied");
        }
      },
      (failure: unknown) => {
        if (latest.current === press) {
          recordRejectedRequest("services/platform/useClipboardCopy", "copy-failed", failure);
          settle("failed");
        }
      },
    );
  };

  return { status, copy };
}
