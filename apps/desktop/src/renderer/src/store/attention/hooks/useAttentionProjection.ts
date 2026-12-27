import { useSharedFeedsState } from "../../hooks/useSharedFeedsState.js";
import {
  attentionProjections,
  withAttentionRetry,
  type AttentionFeed,
  type AttentionReading,
} from "../summary.js";

/** One live projection even with several windows reading from the same service. */
export function useAttentionProjection(feed: AttentionFeed, canRead = true): AttentionReading {
  const reading = useSharedFeedsState(attentionProjections, feed, canRead);
  return withAttentionRetry(feed, reading);
}
