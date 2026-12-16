import { formatCount } from "#renderer/lib/wire/figures.js";
import type { AttentionSummary } from "#renderer/store/attention/summary.js";

/** Only entries that wait for a person speak when the count changes. */
export function describeAttentionSettlement(summary: AttentionSummary): string | null {
  const count = summary.waiting.length;
  if (count === 0) {
    return null;
  }
  return count === 1 ? "One item needs you." : `${formatCount(count)} items need you.`;
}
