import type { AttentionProjection } from "@ai-sidekicks/contracts/attention";
import { ATTENTION_STREAM } from "#shared/daemon/streams.js";
import {
  attentionProjections,
  type AttentionFeed,
  type AttentionFrame,
} from "#renderer/store/attention/summary.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { BridgeFeeds, currentListFeed } from "./bridge-feeds.js";

/** The service sends the whole projection on open and whenever a notification changes. */
export const attentionFeedFor: (bridge: PlatformBridge) => AttentionFeed = new BridgeFeeds(
  (bridge) =>
    currentListFeed<AttentionFrame>(
      bridge,
      ATTENTION_STREAM,
      attentionProjections,
      (payload, isCurrent) => {
        const { items, deviceBanners } = payload as AttentionProjection;
        return { items, deviceBanners, isCurrent };
      },
      (refusal, retryStanding) => ({ refusal, retryStanding }),
    ),
).feedFor;
