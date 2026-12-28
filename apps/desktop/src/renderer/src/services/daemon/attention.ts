import type { AttentionProjection } from "@ai-sidekicks/contracts/attention";
import { ATTENTION_STREAM } from "#shared/daemon/streams.js";
import {
  attentionProjections,
  type AttentionFeed,
  type AttentionReading,
  withAttentionRetry,
  type AttentionFrame,
} from "#renderer/store/attention/summary.js";
import { BridgeFeeds, currentListFeed, machineSource, type MachineSource } from "./bridge-feeds.js";

/** The service sends the whole projection on open and whenever a notification changes. */
export function attentionFeedFor(source: MachineSource): AttentionFeed {
  return feeds.feedFor(machineSource(source));
}

/** The visible bell and background delivery share the same current projection. */
export function followProjection(
  source: MachineSource,
  project: (reading: AttentionReading) => void,
): () => void {
  const feed = attentionFeedFor(source);
  const changed = (): void => {
    const current = attentionProjections.stateOf(feed);
    if (current.phase !== "read" || current.isCurrent()) project(withAttentionRetry(feed, current));
  };
  const release = attentionProjections.watch(feed, changed);
  changed();
  return release;
}

const feeds = new BridgeFeeds<AttentionFeed, MachineSource>((bridge) =>
  currentListFeed<AttentionFrame>(
    bridge,
    ATTENTION_STREAM,
    attentionProjections,
    (payload, isCurrent) => {
      const { items, deviceBanners, deviceVersion } = payload as AttentionProjection;
      return { items, deviceBanners, deviceVersion, isCurrent };
    },
    (refusal, retryStanding) => ({ refusal, retryStanding }),
  ),
);
