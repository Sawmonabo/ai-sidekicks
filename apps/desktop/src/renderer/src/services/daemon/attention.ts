import type { AttentionProjection } from "@ai-sidekicks/contracts/attention";
import { ATTENTION_STREAM } from "#shared/daemon/streams.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { AttentionFeed } from "#renderer/store/attention/hooks/useAttentionProjection.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { BridgeFeeds } from "./bridge-feeds.js";

/** The service sends the whole projection on open and whenever a notification changes. */
export const attentionFeedFor: (bridge: PlatformBridge) => AttentionFeed = new BridgeFeeds(
  attentionFeedOver,
).feedFor;

function attentionFeedOver(bridge: PlatformBridge): AttentionFeed {
  const clock = new RealClock();
  const retries = new ReadRetries(clock);
  return (onFrame) =>
    openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject: ATTENTION_STREAM,
      firstOpenFailure: "refuseAndRetry",
      clock,
      retries,
      open: (deliver, onEnded) => bridge.daemon.subscribe(ATTENTION_STREAM, {}, deliver, onEnded),
      onFrame: (payload) => {
        onFrame(payload as AttentionProjection);
      },
      onReopenRefusal: (refusal) => {
        if (refusal !== undefined) {
          onFrame({ refusal, retryStanding: retries.standing! });
        }
      },
    });
}
