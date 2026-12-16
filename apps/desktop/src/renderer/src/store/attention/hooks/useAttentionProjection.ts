import type { AttentionProjection } from "@ai-sidekicks/contracts/attention";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useSharedFeedsState } from "../../hooks/useSharedFeedsState.js";
import { SharedFeeds, type Feed } from "../../shared-feed.js";
import { AttentionSummary, type AttentionReading } from "../summary.js";

/** The service's complete notification list, or a failure with its retry status. */
export type AttentionFeed = Feed<AttentionFrame>;

type AttentionFrame =
  | AttentionProjection
  | { readonly refusal: Refusal; readonly retryStanding: RetryStanding };

const projections = new SharedFeeds<AttentionFrame, AttentionReading>({
  initial: { phase: "reading" },
  open: () => (_state, frame) =>
    "items" in frame
      ? { phase: "read", summary: new AttentionSummary(frame.items) }
      : { phase: "failed", ...frame },
});

/** One live projection even with several windows reading from the same service. */
export function useAttentionProjection(feed: AttentionFeed, canRead = true): AttentionReading {
  const reading = useSharedFeedsState(projections, feed, canRead);
  return reading.phase === "failed" && reading.retryStanding === "spent"
    ? { ...reading, readAgain: () => projections.reread(feed) }
    : reading;
}
