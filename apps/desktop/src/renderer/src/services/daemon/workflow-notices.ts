// The machine's workflow stream, read. `workflow.subscribe` sends the start hold first and then
// every run, step, schedule and definition change, each handed on as the typed notice. A stream
// that ends is opened again, and its reader told so: whatever moved in the gap went unheard, so it
// reads everything again then too. A re-open that throws is handed on as its refusal, and the next
// re-open that works as the stream opened again.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowSubscribeNotification } from "@ai-sidekicks/contracts/workflow/subscription";

import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { WORKFLOW_NOTICE_STREAM } from "#shared/daemon/streams.js";

/**
 * One frame of the workflow stream: a notice, word that the stream ended and was opened again, so
 * notices between the two were missed, or the refusal of a re-open that threw, while the stream
 * stays down and is tried again.
 */
export type WorkflowNoticeFrame =
  | { readonly kind: "notice"; readonly notice: WorkflowSubscribeNotification }
  | { readonly kind: "reopened" }
  | { readonly kind: "reopenRefused"; readonly refusal: Refusal };

/**
 * Follow all workflows or one session's runs, handing each frame on, and
 * keep it open until released. Each open is reported to the transport's reconnect
 * signal like every stream opening. It never throws: an open that throws, the first included,
 * arrives as a `reopenRefused` frame and is tried again. `clock` times the waits between re-opens.
 */
export function subscribeWorkflowNotices(
  bridge: PlatformBridge,
  clock: Clock,
  onFrame: (frame: WorkflowNoticeFrame) => void,
  onDetached?: () => void,
  sessionId?: SessionId,
): Unsubscribe {
  return openReopeningSubscription({
    signal: bridge.transportReconnect,
    clock,
    subject: WORKFLOW_NOTICE_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, onEnded) => {
      let active = true;
      const release = bridge.daemon.subscribe(
        WORKFLOW_NOTICE_STREAM,
        sessionId === undefined ? {} : { sessionId },
        (payload) => {
          if (active) deliver(payload);
        },
        (end) => {
          if (!active) return;
          active = false;
          // A synchronous reopen can deliver its hold before onReopened is called.
          onDetached?.();
          onEnded(end);
        },
      );
      return () => {
        active = false;
        release();
      };
    },
    onFrame: (payload) => {
      onFrame({ kind: "notice", notice: payload as WorkflowSubscribeNotification });
    },
    // A refusal cleared is always followed by the re-open that cleared it, which says so.
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        onFrame({ kind: "reopenRefused", refusal });
      }
    },
    onReopened: () => {
      onFrame({ kind: "reopened" });
    },
  });
}
