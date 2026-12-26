import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { formatCount } from "#renderer/lib/wire/figures.js";

/** Track every window's baseline so switching windows or opening the list never replays it. */
export function useAttentionSettlementAnnouncement(
  count: number | undefined,
  announceChanges: boolean,
): void {
  useAnnounceWhenChanged(describeCount(count), "polite", {
    isReadSettlement: true,
    isStanding: !announceChanges,
  });
}

function describeCount(count: number | undefined): string | null | undefined {
  if (count === undefined) return undefined;
  if (count === 0) return null;
  return count === 1 ? "One item needs you." : `${formatCount(count)} items need you.`;
}
