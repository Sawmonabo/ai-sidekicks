// The service's session list, read off `session.list`: the list as it stands when the stream
// opens, the acknowledgment that alone carries the subscription's id, in pages when it outgrows
// one message, then each change to it. A re-open the daemon refuses is handed on as the list being
// lost, so its reader says the list could not be read rather than show a list that may be wrong.
// A refused open is retried by itself on the shared retry waits until its retries are spent, then
// only when the transport comes back or a reader asks again; the `lost` frame carries where its
// retries stand. A stream that ends is opened again and restates the list.

import type {
  SessionListChange,
  SessionSubscribeResponse,
} from "@ai-sidekicks/contracts/session/directory";

import { SESSION_LIST_STREAM } from "#shared/daemon/streams.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { SessionDirectoryFeed } from "#renderer/store/session/directory/state.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openReopeningSubscription } from "../../transport/reopening-subscription.js";

/**
 * The window's session list feed over `bridge`, the same function for every caller with that
 * bridge, so every view reading the list shares one stream.
 */
export function sessionDirectoryFeedFor(bridge: PlatformBridge): SessionDirectoryFeed {
  return sessionListFeeds.feedFor(bridge);
}

/** One feed per bridge, made on first ask. */
class SessionListFeeds {
  readonly #feedByBridge = new WeakMap<PlatformBridge, SessionDirectoryFeed>();

  public feedFor(bridge: PlatformBridge): SessionDirectoryFeed {
    const known = this.#feedByBridge.get(bridge);
    if (known !== undefined) {
      return known;
    }
    const feed = sessionListFeedOver(bridge);
    this.#feedByBridge.set(bridge, feed);
    return feed;
  }
}

/** The feeds this window's bridges have handed out. */
const sessionListFeeds = new SessionListFeeds();

function sessionListFeedOver(bridge: PlatformBridge): SessionDirectoryFeed {
  const clock = new RealClock();
  // One count for the feed across its opens, so a reader's read-again after the retries are spent
  // does not start them over; only a delivery does.
  const retries = new ReadRetries(clock);
  return (onFrame) =>
    openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject: SESSION_LIST_STREAM,
      firstOpenFailure: "refuseAndRetry",
      clock,
      retries,
      open: (deliver, onEnded) =>
        bridge.daemon.subscribe(SESSION_LIST_STREAM, {}, deliver, onEnded),
      onFrame: (payload) => {
        const delivery = payload as SessionSubscribeResponse | SessionListChange;
        onFrame(
          "subscriptionId" in delivery
            ? {
                kind: "list",
                sessions: delivery.sessions,
                chatCount: delivery.chatCount,
                isComplete: delivery.isComplete,
              }
            : { kind: "change", change: delivery },
        );
      },
      onReopenRefusal: (refusal) => {
        if (refusal !== undefined) {
          // The retries note each refusal before it arrives here, so a refusal has a standing.
          onFrame({ kind: "lost", refusal, retryStanding: retries.standing! });
        }
      },
    });
}
