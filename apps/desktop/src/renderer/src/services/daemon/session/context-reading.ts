// The ring and Inspector share one stream. Tags and reachable inboxes can change while
// the provider is silent. A usage report leaves both lists alone.

import type { Tag } from "@ai-sidekicks/contracts/tag";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionContextReading,
  SessionContextUpdate,
} from "@ai-sidekicks/contracts/session/inspector";
import type { SessionAddress } from "@ai-sidekicks/contracts/session/methods";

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
  | { readonly kind: "lost" };

interface SessionContextState {
  readonly costChange?: symbol;
  readonly unreadableUsageFile?: string | null;
  readonly tags?: readonly Tag[];
  readonly frame?: SessionContextFrame;
  readonly addresses?: readonly SessionAddress[];
}

type ContextDelivery = SessionContextUpdate | "disconnected" | "refused" | "other-provider";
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
            if (update === "costChanged") return { ...state, costChange: Symbol() };
            if (update === "disconnected")
              return {
                ...state,
                frame: { kind: "empty" },
                addresses: [],
                unreadableUsageFile: null,
              };
            if (update === "refused")
              return {
                ...state,
                frame: { kind: "lost" },
                addresses: [],
                unreadableUsageFile: null,
              };
            if (update === "other-provider") return { ...state, frame: { kind: "empty" } };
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
      ),
  );
}

function followSessionContextReading(
  bridge: PlatformBridge,
  sessionId: SessionId,
  onFrame: (update: ContextDelivery) => void,
): Unsubscribe {
  // The destination may report before a handover commits. Recheck that same report when
  // the lead changes, even if the provider stays silent after the switch.
  const agents = agentListFeedFor(bridge);
  const currentProvider = () =>
    findSessionLead(sessionAgentLists.stateOf(agents, sessionId))?.binding.providerName;
  let provider = currentProvider();
  let latest: SessionContextReading | undefined;
  const publish = (reading: SessionContextReading): void => {
    onFrame(reading.provider === provider ? { reading } : "other-provider");
  };
  const releaseAgents = sessionAgentLists.watch(agents, sessionId, () => {
    const next = currentProvider();
    if (next === provider) return;
    provider = next;
    if (latest !== undefined) publish(latest);
  });
  const releaseContext = openReopeningSubscription<SessionContextUpdate>({
    signal: bridge.transportReconnect,
    subject: SESSION_CONTEXT_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, onEnded) =>
      bridge.daemon.subscribe(SESSION_CONTEXT_STREAM, { sessionId }, deliver, (end) => {
        latest = undefined;
        onFrame("disconnected");
        onEnded(end);
      }),
    onFrame: (update) => {
      if (update !== "costChanged" && "reading" in update) {
        provider = currentProvider();
        latest = update.reading;
        publish(latest);
      } else {
        onFrame(update);
      }
    },
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        latest = undefined;
        onFrame("refused");
      }
    },
  });
  return () => {
    releaseAgents();
    releaseContext();
  };
}
