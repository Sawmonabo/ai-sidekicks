// The attention summary: what the console may say about "what needs me". The answer lives in
// the daemon's projection; this module holds a fold and a reading vocabulary, and derives no
// attention of its own. When the projection is read is `hooks/useAttentionProjection.ts`.

import { isWaiting } from "#shared/attention.js";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { AttentionItem } from "@ai-sidekicks/contracts/attention";

/** An entry about a session or a run in one: every entry but a provider's new build. */
export type SessionAttentionItem = Exclude<AttentionItem, { readonly trigger: "providerBuild" }>;

/** One session the projection read could not cover, with the refusal it answered with. */
export interface RefusedAttentionSession {
  readonly sessionId: string;
  readonly refusal: Refusal;
}

/** One session's live attention, split on the axis suppression keys on. */
export interface AttentionSessionGroup {
  readonly sessionId: string;
  readonly actionable: readonly SessionAttentionItem[];
  readonly informational: readonly SessionAttentionItem[];
}

/** The service delivers all notifications together. A failed stream retries before a press. */
export type AttentionReading =
  | { readonly phase: "reading" }
  | {
      readonly phase: "failed";
      readonly refusal: ExtendedRefusal;
      readonly retryStanding: RetryStanding;
      readonly readAgain?: () => void;
    }
  | { readonly phase: "read"; readonly summary: AttentionSummary };

/** A notification baseline for a set of addressed sessions. */
export interface AnsweredAttentionReading {
  readonly phase: "read";
  readonly summary: AttentionSummary;
  readonly droppedCount: number;
  readonly refusedSessions: readonly RefusedAttentionSession[];
  readonly addressedSessionIds: readonly string[];
}

/**
 * The fold over one projection read.
 *
 * One value answers every view of the projection, so they cannot disagree about what "live"
 * means. It counts nothing the daemon did not send: the only arithmetic is
 * partitioning and ordering, and severity is read off each item. A resolved item is dropped at
 * construction, since `resolvedAt` is the daemon's word that it has cleared. A provider's new build
 * belongs to no session, so it is live but in no group, and the count never sees it.
 */
export class AttentionSummary {
  readonly #liveItems: readonly AttentionItem[];
  readonly #groups: readonly AttentionSessionGroup[];
  /** The entries counted on the bell, newest first. */
  public readonly waiting: readonly AttentionItem[];
  /** Unseen informational entries and current provider builds, newest first. */
  public readonly earlier: readonly AttentionItem[];

  public constructor(items: readonly AttentionItem[]) {
    this.#liveItems = oldestFirst(
      items.filter((item) => item.trigger === "providerBuild" || item.resolvedAt === undefined),
    );
    this.#groups = groupBySession(this.#liveItems);
    const newestFirst = [...this.#liveItems].reverse();
    this.waiting = newestFirst.filter(isWaiting);
    this.earlier = newestFirst.filter(
      (item) =>
        item.trigger === "providerBuild" || (item.severity === "informational" && !item.seen),
    );
  }

  /**
   * Every unresolved item, oldest first.
   *
   * The order is established here because the projection states no ordering.
   */
  public get liveItems(): readonly AttentionItem[] {
    return this.#liveItems;
  }

  /**
   * Live session items grouped by session, sessions ordered by their oldest item.
   *
   * Derived from {@link liveItems}: over an oldest-first list, first appearance is the
   * session's oldest item, so no second sort is needed.
   */
  public get groups(): readonly AttentionSessionGroup[] {
    return this.#groups;
  }

  /** True while any session has actionable attention. Drives the density fold. */
  public get hasActionable(): boolean {
    return this.#groups.some((group) => group.actionable.length > 0);
  }
}

/**
 * The live items in the order a person reads them: oldest first.
 *
 * Each stamp is parsed once and the readings are sorted, rather than parsing inside the
 * comparator. `compareInstants` sorts an unreadable stamp last, and the sort is stable, so
 * items stamped at the same instant keep the projection's order.
 */
function oldestFirst(items: readonly AttentionItem[]): readonly AttentionItem[] {
  return items
    .map((item) => ({ item, createdAt: parseInstant(item.createdAt) }))
    .sort((left, right) => compareInstants(left.createdAt, right.createdAt, "oldest-first"))
    .map((stamped) => stamped.item);
}

function groupBySession(items: readonly AttentionItem[]): readonly AttentionSessionGroup[] {
  const bySessionId = new Map<
    string,
    { actionable: SessionAttentionItem[]; informational: SessionAttentionItem[] }
  >();
  for (const item of items) {
    if (item.trigger === "providerBuild") {
      continue;
    }
    const existing = bySessionId.get(item.sessionId) ?? { actionable: [], informational: [] };
    if (item.severity === "actionable") {
      existing.actionable.push(item);
    } else {
      existing.informational.push(item);
    }
    bySessionId.set(item.sessionId, existing);
  }
  return [...bySessionId].map(([sessionId, split]) => ({
    sessionId,
    actionable: split.actionable,
    informational: split.informational,
  }));
}

/** What every view and every announcement calls what this read was of. */
export const ATTENTION_SUBJECT = "notifications";
