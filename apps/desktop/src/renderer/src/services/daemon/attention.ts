import type { AttentionProjection } from "@ai-sidekicks/contracts/attention";
import { ATTENTION_STREAM } from "#shared/daemon/streams.js";
import {
  attentionProjections,
  type AttentionFeed,
  type AttentionReading,
  withAttentionRetry,
  type AttentionFrame,
} from "#renderer/store/attention/summary.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { BridgeFeeds, currentListFeed } from "./bridge-feeds.js";

/** The service sends the whole projection on open and whenever a notification changes. */
export function attentionFeedFor(source: Source): AttentionFeed {
  // The selected window and the background device reader own the same feed.
  const desktop = source.desktop;
  const target = source.remote
    ? desktop?.directory.forMachine(source.remote.machineId)
    : desktop?.local;
  return feeds.feedFor(source.web?.machine ?? (target?.daemon === source.daemon ? target : source));
}

/** The visible bell and background delivery share the same current projection. */
export function followProjection(
  source: Source,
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

type Source = Pick<PlatformBridge, "daemon" | "transportReconnect" | "web" | "desktop" | "remote">;

const feeds = new BridgeFeeds<AttentionFeed, Source>((bridge) =>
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
);
