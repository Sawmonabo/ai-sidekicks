import type { AppLinkTarget } from "@ai-sidekicks/contracts/app-link/target";
import type { NotificationSettings } from "@ai-sidekicks/contracts/machine/settings";
import type {
  AttentionItem,
  AttentionProjection,
  DeviceBanner,
} from "@ai-sidekicks/contracts/attention";

/** Only newly offered entries on a continuous device stream can post. */
export interface DeviceAttention {
  readonly liveItems: readonly AttentionItem[];
  readonly deviceBanners: NonNullable<AttentionProjection["deviceBanners"]>;
}

/** Reconcile each standing banner against the current moment, including a
 * completion that replaced a question. */
export function liveMoments(frame: DeviceAttention): Map<string, boolean> {
  const moments = new Map<string, boolean>();
  for (const item of frame.liveItems) {
    if (item.trigger === "providerBuild") continue;
    moments.set(item.momentId, isWaiting(item) || moments.get(item.momentId) === true);
  }
  return moments;
}

/** Keep the machine's priority order. A merge by the local desktop may clear
 * a banner state, but cannot turn a previously offered entry into a new one. */
export function* newBanners(
  previous: DeviceAttention,
  current: DeviceAttention,
  enabled: () => NotificationSettings["kinds"] | undefined,
): Generator<{ banner: DeviceBanner; item: Exclude<AttentionItem, { trigger: "providerBuild" }> }> {
  const known = new Set(
    previous.deviceBanners.flatMap((group) => group.map(({ entryId }) => entryId)),
  );
  for (const item of previous.liveItems) if (item.bannerState !== undefined) known.add(item.id);
  const items = new Map(current.liveItems.map((item) => [item.id, item]));
  for (const group of current.deviceBanners) {
    const kinds = enabled();
    if (!kinds) return;
    const banner = group.find((candidate) => kinds[candidate.kind]);
    if (!banner || known.has(banner.entryId)) continue;
    const item = items.get(banner.entryId);
    if (item && item.trigger !== "providerBuild") yield { banner, item };
  }
}

/** The bell and the app icon count the same outstanding requests for the person. */
export function isWaiting(item: AttentionItem): boolean {
  return (
    item.trigger !== "providerBuild" &&
    item.resolvedAt === undefined &&
    item.severity === "actionable"
  );
}

/** Where both the bell entry and the desktop banner lead, including an agent in a workflow. */
export function attentionTarget(
  item: Exclude<AttentionItem, { trigger: "providerBuild" }>,
): AppLinkTarget {
  const workflowRunId = item.trigger === "workflowNotify" ? item.runId : item.workflowRunId;
  return workflowRunId === undefined
    ? { kind: "session", sessionId: item.sessionId }
    : { kind: "workflowRun", workflowRunId };
}
