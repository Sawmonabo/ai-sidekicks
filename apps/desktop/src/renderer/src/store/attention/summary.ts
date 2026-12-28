// The attention summary: what the console may say about "what needs me". The answer lives in
// the daemon's projection; this module holds a fold and a reading vocabulary, and derives no
// attention of its own. When the projection is read is `hooks/useAttentionProjection.ts`.

import { attentionTarget, isWaiting } from "#shared/attention.js";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { AttentionItem, AttentionProjection } from "@ai-sidekicks/contracts/attention";
import { SharedFeeds, type Feed } from "../shared-feed.js";

/** The service's complete notification list, or a failure with its retry status. */
export type AttentionFeed = Feed<AttentionFrame>;

/** Each projection is authoritative only while its own subscription remains connected. */
export type AttentionFrame =
  | {
      readonly items: AttentionProjection["items"];
      readonly deviceBanners?: AttentionProjection["deviceBanners"];
      readonly deviceVersion?: AttentionProjection["deviceVersion"];
      readonly isCurrent: () => boolean;
    }
  | { readonly refusal: Refusal; readonly retryStanding: RetryStanding };

/** The service delivers all notifications together. A failed stream retries before a press. */
export type AttentionReading =
  | { readonly phase: "reading" }
  | {
      readonly phase: "failed";
      readonly refusal: Refusal;
      readonly retryStanding: RetryStanding;
      readonly readAgain?: () => void;
      /** The sessions track keeps its last marks while the service reconnects. */
      readonly lastUnseenCompletions: ReadonlySet<string> | undefined;
    }
  | {
      readonly phase: "read";
      readonly summary: AttentionSummary;
      readonly deviceVersion?: AttentionProjection["deviceVersion"];
      readonly isCurrent: () => boolean;
    };

/**
 * The fold over one projection read.
 *
 * One value answers every view of the projection, so they cannot disagree about what "live"
 * means. It counts nothing the daemon did not send: the only arithmetic is
 * partitioning and ordering, and severity is read off each item. A resolved item is dropped at
 * construction, since `resolvedAt` is the daemon's word that it has cleared.
 */
export class AttentionSummary {
  /** Every unresolved item, newest first. */
  public readonly liveItems: readonly AttentionItem[];
  /** The entries counted on the bell, newest first. */
  public readonly waiting: readonly AttentionItem[];
  /** Unseen informational entries and current provider builds, newest first. */
  public readonly earlier: readonly AttentionItem[];
  /** Unseen completions and watched changes that open a session. */
  public readonly unseenCompletions: ReadonlySet<string>;

  /** A device selects the first enabled kind from each newly decided window. */
  public readonly deviceBanners: NonNullable<AttentionProjection["deviceBanners"]>;

  public constructor(
    items: readonly AttentionItem[],
    deviceBanners: AttentionProjection["deviceBanners"] = [],
  ) {
    this.deviceBanners = deviceBanners;
    this.liveItems = newestFirst(
      items.filter((item) => item.trigger === "providerBuild" || item.resolvedAt === undefined),
    );
    this.waiting = this.liveItems.filter(isWaiting);
    this.earlier = this.liveItems.filter(
      (item) =>
        item.trigger === "providerBuild" || (item.severity === "informational" && !item.seen),
    );
    const unseen = new Set<string>();
    for (const item of this.earlier) {
      if (
        (item.trigger === "runCompleted" || item.trigger === "requestUpdated") &&
        attentionTarget(item).kind === "session"
      ) {
        unseen.add(item.sessionId);
      }
    }
    this.unseenCompletions = unseen;
  }
}

/** Only a spent automatic retry presents a manual retry, on the same stream. */
export function withAttentionRetry(
  feed: AttentionFeed,
  reading: AttentionReading,
): AttentionReading {
  return reading.phase === "failed" && reading.retryStanding === "spent"
    ? { ...reading, readAgain: () => attentionProjections.reread(feed) }
    : reading;
}

/** A failed read cannot turn a filled dot hollow. Only the service can mark an entry seen. */
export function unseenCompletionsOf(reading: AttentionReading): ReadonlySet<string> | undefined {
  if (reading.phase === "read") return reading.summary.unseenCompletions;
  return reading.phase === "failed" ? reading.lastUnseenCompletions : undefined;
}

/**
 * The live items in the order a person reads them, newest first.
 *
 * Each stamp is parsed once and the readings are sorted, rather than parsing inside the
 * comparator. `compareInstants` sorts an unreadable stamp last, and the sort is stable, so
 * items stamped at the same instant keep the projection's order.
 */
function newestFirst(items: readonly AttentionItem[]): readonly AttentionItem[] {
  return items
    .map((item) => ({ item, createdAt: parseInstant(item.createdAt) }))
    .sort((left, right) => compareInstants(left.createdAt, right.createdAt, "newest-first"))
    .map((stamped) => stamped.item);
}

/** A reconnect and the list's manual retry reopen the same feed. */
export const attentionProjections: SharedFeeds<AttentionFrame, AttentionReading> = new SharedFeeds<
  AttentionFrame,
  AttentionReading
>({
  initial: { phase: "reading" },
  open: () => (state, frame) =>
    "items" in frame
      ? {
          phase: "read",
          summary: new AttentionSummary(frame.items, frame.deviceBanners),
          deviceVersion: frame.deviceVersion,
          isCurrent: frame.isCurrent,
        }
      : { phase: "failed", ...frame, lastUnseenCompletions: unseenCompletionsOf(state) },
});

/** What every view and every announcement calls what this read was of. */
export const ATTENTION_SUBJECT = "notifications";
