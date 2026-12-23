// The ring and Inspector share one stream. A listener can change while the provider is silent,
// and a usage report leaves the list of reachable inboxes alone.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionContextReading,
  SessionContextUpdate,
} from "@ai-sidekicks/contracts/session/inspector";
import type { SessionAddress } from "@ai-sidekicks/contracts/session/methods";

import { SESSION_CONTEXT_STREAM } from "#shared/daemon/streams.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";

/** The current context reading, its absence, or a refusal to follow the session. */
export type SessionContextFrame =
  | { readonly kind: "read"; readonly reading: SessionContextReading }
  | { readonly kind: "empty" }
  | { readonly kind: "lost" };

interface SessionContextState {
  readonly frame?: SessionContextFrame;
  readonly addresses?: readonly SessionAddress[];
}

type ContextDelivery = SessionContextUpdate | "disconnected" | "refused";
type ContextFeed = SharedFeed<ContextDelivery, SessionContextState | undefined>;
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
      new SharedFeed<ContextDelivery, SessionContextState | undefined>(
        (onFrame) => followSessionContextReading(bridge, sessionId, onFrame),
        {
          initial: undefined,
          open: () => (state, update) => {
            if (update === "disconnected") return { frame: { kind: "empty" }, addresses: [] };
            if (update === "refused") return { frame: { kind: "lost" }, addresses: [] };
            if ("reading" in update) {
              return { ...state, frame: { kind: "read", reading: update.reading } };
            }
            // A session can be reachable before it has any measured usage.
            const frame = state?.frame;
            return {
              frame: frame === undefined || frame.kind === "lost" ? { kind: "empty" } : frame,
              addresses: update.addresses,
            };
          },
        },
      ),
  );
}

function followSessionContextReading(
  bridge: PlatformBridge,
  sessionId: SessionId,
  onFrame: (update: ContextDelivery) => void,
): Unsubscribe {
  return openReopeningSubscription<SessionContextUpdate>({
    signal: bridge.transportReconnect,
    subject: SESSION_CONTEXT_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, onEnded) =>
      bridge.daemon.subscribe(SESSION_CONTEXT_STREAM, { sessionId }, deliver, (end) => {
        onFrame("disconnected");
        onEnded(end);
      }),
    onFrame,
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        onFrame("refused");
      }
    },
  });
}
