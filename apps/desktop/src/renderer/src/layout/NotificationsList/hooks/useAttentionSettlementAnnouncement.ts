import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import type { AttentionReading } from "#renderer/store/attention/summary.js";
import { describeAttentionSettlement } from "../attention-sentences.js";

/** A standing count stays silent. Only a later change speaks. */
export function useAttentionSettlementAnnouncement(reading: AttentionReading): void {
  useAnnounceWhenChanged(
    reading.phase === "read" ? describeAttentionSettlement(reading.summary) : undefined,
    "polite",
    { isReadSettlement: true },
  );
}
