// The account quota fold: which reading is current for each `(accountId, limitId, window)`, and
// how it is read out. It is pure and opens no wire, so tests drive it without a bridge.
//
// The key holds all three because neither the limit id nor the window alone tells windows apart:
// one provider publishes several limits of one length, and another files two windows of
// different lengths under one limit id. A window is named by its length, or by its label where
// the provider sent no length.
//
// The newer credential generation wins. Within one generation a same-window reading never
// moves backward. Consumption inside one window rises monotonically, so a lower
// `usedPercent` for the same `limitId` and `resetsAt` is an erroneous or out-of-order
// reading, and storing it on timestamp alone would hide imminent exhaustion. Only then does
// observation time decide, with a complete read winning a tie against a push. A moved `resetsAt` is a
// window reset, not a regression, so a lower reading under a new `resetsAt` is stored normally.
//
// A reading behind its own account's current `credentialGeneration` is stale as a fact, since a
// credential-home rebuild does not clear stored readings.

import type {
  ProviderAccount,
  ProviderAccountUsageWindow,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";

import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { structuralKey } from "#renderer/lib/structural-key.js";

import {
  listedAccount,
  type ListedProviderAccount,
} from "#renderer/lib/provider-accounts/listing.js";

/** One provider account's quota in one limit window, as a view renders it. */
export interface ProviderQuotaReading {
  readonly accountId: string;
  readonly limitId: string;
  /**
   * The window's length in minutes, which tells apart two windows of one limit; `undefined`
   * where the provider sent none and the window's label names it.
   */
  readonly windowMins: number | undefined;
  /** What the account is named by. */
  readonly accountLabel: string;
  /**
   * The window's own label where the provider publishes one, and its `limitId` verbatim where
   * it does not, since inventing a name would put a word on screen no provider used.
   */
  readonly limitLabel: string;
  /** Utilization as sent, not clamped: a soft limit can be over-consumed. */
  readonly usedPercent: number;
  /** RFC 3339 where the provider supplied one. A countdown renders only if it did. */
  readonly resetsAt: string | undefined;
  /** RFC 3339 observation instant — the merge key. */
  readonly observedAt: string;
  /**
   * True when this reading was observed under an older credential generation than its account
   * is on now. The provider-side allowance keeps running while the home is empty, so the
   * reading stays the best figure available and is presented as one taken before the current
   * credential.
   */
  readonly isStale: boolean;
}

/**
 * What merging one reading into the fold did. The two held arms are distinct: a reading held
 * because a newer observation stands is the ordinary case, while one held by the monotonicity
 * guard is a reading the wire should not have sent, and the caller records it.
 */
export const USAGE_WINDOW_MERGE_DISPOSITIONS = [
  "stored",
  "held",
  "dropped-below-high-water",
] as const;

/** One merge outcome, derived from the tuple above. */
export type UsageWindowMergeDisposition = (typeof USAGE_WINDOW_MERGE_DISPOSITIONS)[number];

/**
 * Which of two readings for one key is current.
 *
 * Credential generation precedes the high-water mark and observation time. Arrival order
 * breaks ties within a single source.
 */
export function decideUsageWindowMerge(
  candidate: ProviderAccountUsageWindow,
  held: ProviderAccountUsageWindow,
  isCandidateLaterArrival: boolean,
): UsageWindowMergeDisposition {
  if (candidate.observedCredentialGeneration !== held.observedCredentialGeneration) {
    return candidate.observedCredentialGeneration > held.observedCredentialGeneration
      ? "stored"
      : "held";
  }
  if (isSameWindow(candidate, held) && candidate.usedPercent < held.usedPercent) {
    return "dropped-below-high-water";
  }
  const ranked = compareInstants(
    parseInstant(candidate.observedAt),
    parseInstant(held.observedAt),
    "newest-first",
  );
  if (ranked === 0) {
    if (candidate.source !== held.source) return candidate.source === "probe" ? "stored" : "held";
    return isCandidateLaterArrival ? "stored" : "held";
  }
  return ranked < 0 ? "stored" : "held";
}

/**
 * Two windows of one limit in length order, a window the provider sent with no length first, so a
 * list of them keeps its places from render to render.
 */
export function compareWindowLengths(left: number | undefined, right: number | undefined): number {
  return (left ?? 0) - (right ?? 0);
}

/**
 * Whether two readings describe the same limit window.
 *
 * Only readings under one key are compared, so the account and the length already match. An
 * absent reset cannot prove the readings belong to one window. A credential change can also
 * replace the underlying account, so its first reading starts a new high-water mark.
 */
function isSameWindow(
  candidate: ProviderAccountUsageWindow,
  held: ProviderAccountUsageWindow,
): boolean {
  return (
    candidate.limitId === held.limitId &&
    candidate.resetsAt !== undefined &&
    candidate.resetsAt === held.resetsAt
  );
}

/** One quota row with the arrival ordinal that breaks an exact `observedAt` tie. */
interface HeldQuotaWindow {
  readonly usageWindow: ProviderAccountUsageWindow;
  readonly arrivalOrdinal: number;
}

const NO_READINGS: readonly ProviderQuotaReading[] = Object.freeze([]);

/**
 * The accounts and quota rows one bridge has seen, and the readings they compose into. The
 * merge rule and the arrival ordinal that breaks its ties are one piece of state, so the fold
 * hands out ordinals itself.
 */
export class ProviderAccountFold {
  readonly #accountsById = new Map<string, ListedProviderAccount>();
  readonly #windowsByKey = new Map<string, HeldQuotaWindow>();
  #nextArrivalOrdinal = 0;

  /**
   * Record an account whole, labeled in the words of `section`, its provider's section. The
   * registry sends state, not deltas. An account its provider has not named, still signing in or
   * put again without its name, is not held, since it has no row.
   */
  public putAccount(account: ProviderAccount, section: ProviderSection): void {
    const listed = listedAccount(account, section);
    if (listed === undefined) {
      this.#accountsById.delete(account.accountId);
    } else {
      this.#accountsById.set(account.accountId, listed);
    }
  }

  /**
   * Drops an account and every reading filed under it. `accountId` is daemon-minted and
   * immutable, so a re-registration mints a new one and the old rows could never be claimed.
   */
  public forgetAccount(accountId: string): void {
    this.#accountsById.delete(accountId);
    for (const [key, held] of this.#windowsByKey) {
      if (held.usageWindow.accountId === accountId) {
        this.#windowsByKey.delete(key);
      }
    }
  }

  /** A complete limits read may retire a window without replacing it. Apply held pushes after. */
  public retainUsageWindows(windows: readonly ProviderAccountUsageWindow[]): void {
    const current = new Set(windows.map(quotaKey));
    for (const key of this.#windowsByKey.keys()) {
      if (!current.has(key)) this.#windowsByKey.delete(key);
    }
  }

  /** Merge one reading under its `(accountId, limitId, window)` key, and say what that did. */
  public mergeUsageWindow(usageWindow: ProviderAccountUsageWindow): UsageWindowMergeDisposition {
    const key = quotaKey(usageWindow);
    const held = this.#windowsByKey.get(key);
    const arrivalOrdinal = this.#nextArrivalOrdinal;
    this.#nextArrivalOrdinal += 1;
    if (held === undefined) {
      this.#windowsByKey.set(key, { usageWindow, arrivalOrdinal });
      return "stored";
    }
    const disposition = decideUsageWindowMerge(
      usageWindow,
      held.usageWindow,
      arrivalOrdinal > held.arrivalOrdinal,
    );
    if (disposition === "stored") {
      this.#windowsByKey.set(key, { usageWindow, arrivalOrdinal });
    }
    return disposition;
  }

  /** One reading per key, ordered by account, then limit label, then window length. */
  public readings(): readonly ProviderQuotaReading[] {
    const readings: ProviderQuotaReading[] = [];
    for (const held of this.#windowsByKey.values()) {
      const account = this.#accountsById.get(held.usageWindow.accountId);
      if (account === undefined) {
        // A reading whose account the registry does not carry is dropped rather than rendered
        // under an opaque id nobody chose.
        continue;
      }
      readings.push(readingFor(held.usageWindow, account));
    }
    return readings.length === 0 ? NO_READINGS : readings.sort(compareByLabels);
  }

  /**
   * Every account the registry carries, whole, in the order it was first seen.
   *
   * Beside {@link accountLabels} because a view that lists the registry needs the rows
   * (`billingMode`, health, generation, timestamps), not only the label. Arrival order, not a
   * sort: an account put again keeps its position and a new one appends, so a row does not move
   * under a person's cursor.
   */
  public accounts(): readonly ListedProviderAccount[] {
    return [...this.#accountsById.values()];
  }

  /**
   * Every quota reading currently held, one per `(accountId, limitId, window)`: the
   * superseded set, not everything ever seen. A view that renders a window's own members reads
   * the wire row rather than a projection of it.
   */
  public usageWindows(): readonly ProviderAccountUsageWindow[] {
    return [...this.#windowsByKey.values()].map((held) => held.usageWindow);
  }

  /**
   * Every account the registry carries, by the id the daemon minted for it.
   *
   * Off the same held accounts as the readings, so a view naming a paying account joins
   * `accountId` to its label here instead of taking its own `provider.account.list`, which
   * would be a second reading of one registry. Separate from {@link readings} because an
   * account with no observed window still has a label to render.
   */
  public accountLabels(): ReadonlyMap<string, string> {
    const labels = new Map<string, string>();
    for (const account of this.#accountsById.values()) {
      labels.set(account.accountId, account.label);
    }
    return labels;
  }
}

/**
 * The `(accountId, limitId, window)` key, spelled once through the console's tuple encoder, the
 * window by its length or, with none, by its label. `limitId` is free-form on the wire, so a
 * plain separator join could fold two limits of one account onto one reading.
 */
export function quotaKey(usageWindow: ProviderAccountUsageWindow): string {
  const { windowMins } = usageWindow;
  return structuralKey([
    usageWindow.accountId,
    usageWindow.limitId,
    windowMins === undefined ? "label" : "length",
    windowMins === undefined ? (usageWindow.label ?? "") : String(windowMins),
  ]);
}

/** One window and its account, as a view renders the pair. */
function readingFor(
  usageWindow: ProviderAccountUsageWindow,
  account: ListedProviderAccount,
): ProviderQuotaReading {
  return {
    accountId: usageWindow.accountId,
    limitId: usageWindow.limitId,
    windowMins: usageWindow.windowMins,
    accountLabel: account.label,
    limitLabel: usageWindow.label ?? usageWindow.limitId,
    usedPercent: usageWindow.usedPercent,
    resetsAt: usageWindow.resetsAt,
    observedAt: usageWindow.observedAt,
    isStale: usageWindow.observedCredentialGeneration < account.credentialGeneration,
  };
}

/**
 * Ordered by label so two renders of one reading place a chip in the same position. Not by
 * urgency: a chip that moves when its number moves is hard to re-find when it matters.
 */
function compareByLabels(left: ProviderQuotaReading, right: ProviderQuotaReading): number {
  const byAccount = left.accountLabel.localeCompare(right.accountLabel);
  if (byAccount !== 0) {
    return byAccount;
  }
  const byLimit = left.limitLabel.localeCompare(right.limitLabel);
  return byLimit === 0 ? compareWindowLengths(left.windowMins, right.windowMins) : byLimit;
}
