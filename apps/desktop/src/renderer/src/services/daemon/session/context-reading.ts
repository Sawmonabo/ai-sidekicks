// A session's context reading as the daemon sends it, followed through `session.context.subscribe`,
// which delivers the reading now and again on each usage report, model change and compaction start
// or end. A refused stream is handed on as the reading being lost.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionContextReading } from "@ai-sidekicks/contracts/session/inspector";

import { SESSION_CONTEXT_STREAM } from "#shared/daemon/streams.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";

/** One delivery: the session's context reading, or word that it could not be read. */
export type SessionContextFrame =
  | { readonly kind: "read"; readonly reading: SessionContextReading }
  | { readonly kind: "lost" };

type ContextFeed = SharedFeed<SessionContextFrame, SessionContextFrame | undefined>;
const CONTEXT = new HeldValueKey<ContextFeed>();

/** The ring and Inspector hold one context stream until the last reader releases it. */
export function sessionContextFeed(
  bridge: PlatformBridge,
  session: SessionStore,
  sessionId: SessionId,
): ContextFeed {
  return session.heldValues.valueOf(
    CONTEXT,
    () =>
      new SharedFeed<SessionContextFrame, SessionContextFrame | undefined>(
        (onFrame) => followSessionContextReading(bridge, sessionId, onFrame),
        { initial: undefined, open: () => (_state, frame) => frame },
      ),
  );
}

/** Follow one session's context reading, handing each frame on, until the handle releases it. */
function followSessionContextReading(
  bridge: PlatformBridge,
  sessionId: SessionId,
  onFrame: (frame: SessionContextFrame) => void,
): Unsubscribe {
  return openReopeningSubscription<SessionContextReading>({
    signal: bridge.transportReconnect,
    subject: SESSION_CONTEXT_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, onEnded) =>
      bridge.daemon.subscribe(SESSION_CONTEXT_STREAM, { sessionId }, deliver, onEnded),
    onFrame: (reading) => onFrame({ kind: "read", reading }),
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        onFrame({ kind: "lost" });
      }
    },
  });
}
