// A session's context reading as the daemon sends it, followed through `session.context.subscribe`,
// which delivers the reading now and again on each usage report, model change and compaction start
// or end. A refused stream is handed on as the reading being lost.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionContextReading } from "@ai-sidekicks/contracts/session/inspector";

import { SESSION_CONTEXT_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";

/** One delivery: the session's context reading, or word that it could not be read. */
export type SessionContextFrame =
  | { readonly kind: "read"; readonly reading: SessionContextReading }
  | { readonly kind: "lost" };

/** Follow one session's context reading, handing each frame on, until the handle releases it. */
export function followSessionContextReading(
  bridge: PlatformBridge,
  sessionId: SessionId,
  onFrame: (frame: SessionContextFrame) => void,
): Unsubscribe {
  return openReopeningSubscription({
    signal: bridge.transportReconnect,
    subject: SESSION_CONTEXT_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, onEnded) =>
      bridge.daemon.subscribe(SESSION_CONTEXT_STREAM, { sessionId }, deliver, onEnded),
    onFrame: (payload: unknown) => {
      onFrame({ kind: "read", reading: payload as SessionContextReading });
    },
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        onFrame({ kind: "lost" });
      }
    },
  });
}
