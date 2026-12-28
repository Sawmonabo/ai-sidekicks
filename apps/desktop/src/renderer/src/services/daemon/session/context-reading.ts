// The ring and Inspector share one stream. Tags and reachable inboxes can change while
// the provider is silent. A usage report leaves both lists alone.

import type { Tag } from "@ai-sidekicks/contracts/tag";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  QuotaContinuation,
  SessionContextReading,
  SessionContextUpdate,
} from "@ai-sidekicks/contracts/session/inspector";
import type { SessionAddress } from "@ai-sidekicks/contracts/session/methods";

import { RealClock, type Clock } from "#renderer/lib/clock.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { SESSION_CONTEXT_STREAM } from "#shared/daemon/streams.js";
import { findSessionLead, sessionAgentLists } from "#renderer/store/agents/list.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";
import { agentListFeedFor } from "../agent-list.js";

/** The current context reading, its absence, or a refusal to follow the session. */
export type SessionContextFrame =
  | { readonly kind: "read"; readonly reading: SessionContextReading }
  | { readonly kind: "empty" }
  | { readonly kind: "lost"; readonly retryStanding: RetryStanding };

interface SessionContextState {
  readonly quotaContinuation?: QuotaContinuation | null | undefined;
  readonly costChange?: symbol;
  readonly unreadableUsageFile?: string | null;
  readonly tags?: readonly Tag[];
  readonly frame?: SessionContextFrame;
  readonly addresses?: readonly SessionAddress[];
}

type ContextDelivery =
  | SessionContextUpdate
  | "disconnected"
  | { readonly refused: RetryStanding }
  | "other-provider";
type ContextFeed = SharedFeed<ContextDelivery, SessionContextState | undefined>;
const CONTEXT = new HeldValueKey<ContextFeed>();

/** The ring and Inspector hold one context stream until the last reader releases it. */
export function sessionContextFeed(
  bridge: PlatformBridge,
  session: SessionStore,
  sessionId: SessionId,
): ContextFeed {
  return session.heldValues.valueOf(CONTEXT, () => {
    const clock = new RealClock();
    const retries = new ReadRetries(clock);
    return new SharedFeed<ContextDelivery, SessionContextState | undefined>(
      (onFrame) => followSessionContextReading(bridge, sessionId, onFrame, clock, retries),
      {
        initial: undefined,
        open: () => (state, update) => {
          if (update === "disconnected")
            return {
              ...state,
              frame: { kind: "empty" },
              quotaContinuation: undefined,
              addresses: [],
              unreadableUsageFile: null,
            };
          if (update === "other-provider") return { ...state, frame: { kind: "empty" } };
          if ("refused" in update)
            return {
              ...state,
              frame: { kind: "lost", retryStanding: update.refused },
              quotaContinuation: undefined,
              addresses: [],
              unreadableUsageFile: null,
            };
          if ("costChanged" in update) return { ...state, costChange: Symbol() };
          if ("quotaContinuation" in update)
            return { ...state, quotaContinuation: update.quotaContinuation };
          if ("unreadableUsageFile" in update)
            return { ...state, unreadableUsageFile: update.unreadableUsageFile };
          if ("tags" in update) return { ...state, tags: update.tags };
          if ("reading" in update) {
            return { ...state, frame: { kind: "read", reading: update.reading } };
          }
          // A session can be reachable before it has any measured usage.
          const frame = state?.frame;
          return {
            ...state,
            frame: frame === undefined || frame.kind === "lost" ? { kind: "empty" } : frame,
            addresses: update.addresses,
          };
        },
      },
    );
  });
}

function followSessionContextReading(
  bridge: PlatformBridge,
  sessionId: SessionId,
  onFrame: (update: ContextDelivery) => void,
  clock: Clock,
  retries: ReadRetries,
): Unsubscribe {
  // The destination may report before a handover commits. Recheck that same report when
  // the lead changes, even if the provider stays silent after the switch.
  const agents = agentListFeedFor(bridge);
  const currentProvider = () =>
    findSessionLead(sessionAgentLists.stateOf(agents, sessionId))?.binding.providerName;
  let provider = currentProvider();
  let latest: SessionContextReading | undefined;
  const releaseAgents = sessionAgentLists.watch(agents, sessionId, () => {
    const next = currentProvider();
    if (next === provider) return;
    provider = next;
    if (latest !== undefined) {
      onFrame(latest.provider === provider ? { reading: latest } : "other-provider");
    }
  });
  const releaseContext = openReopeningSubscription<SessionContextUpdate>({
    clock,
    retries,
    signal: bridge.transportReconnect,
    subject: SESSION_CONTEXT_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, onEnded, isCurrent) =>
      bridge.daemon.subscribe(SESSION_CONTEXT_STREAM, { sessionId }, deliver, (end) => {
        if (!isCurrent()) return;
        latest = undefined;
        onFrame("disconnected");
        onEnded(end);
      }),
    onFrame: (update) => {
      if ("reading" in update) {
        const reading = update.reading;
        if (reading.sessionId !== sessionId) return;
        latest = reading;
        // A report racing a handover must not clear the active lead's last reading.
        if (reading.provider === provider) onFrame(update);
      } else {
        onFrame(update);
      }
    },
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        latest = undefined;
        onFrame({ refused: retries.standing! });
      }
    },
  });
  return () => {
    releaseAgents();
    releaseContext();
  };
}
