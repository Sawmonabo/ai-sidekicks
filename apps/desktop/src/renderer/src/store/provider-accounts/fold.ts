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
// Signing out retains usage history. Readings from earlier credentials are stale.

import type {
  ProviderAccount,
  ProviderAccountListResponse,
  ProviderAccountUsageWindow,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";

import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { structuralKey } from "#renderer/lib/structural-key.js";

import {
  listedAccount,
  type ListedProviderAccount,
} from "#renderer/lib/provider-accounts/listing.js";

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
 * The accounts and quota rows one bridge has seen, and the readings they compose into. The
 * merge rule and the arrival ordinal that breaks its ties are one piece of state, so the fold
 * hands out ordinals itself.
 */
export class ProviderAccountFold {
  readonly #accountsById = new Map<string, ProviderAccount>();
  readonly #windowsByKey = new Map<string, HeldQuotaWindow>();
  #nextArrivalOrdinal = 0;

  /** Keep even an unnamed payer. Only a view drawing labels omits it. */
  public putAccount(account: ProviderAccount): void {
    const held = this.#accountsById.get(account.accountId);
    if (held && held.credentialGeneration > account.credentialGeneration) return;
    this.#accountsById.set(account.accountId, account);
  }

  /** The list's order decides which account inherits the default after removal. */
  public replaceAccounts(accounts: readonly ProviderAccount[]): void {
    const current = new Map(accounts.map((account) => [account.accountId, account]));
    for (const { accountId, credentialGeneration } of this.#accountsById.values()) {
      const account = current.get(accountId);
      // A restore can also return an account to an earlier generation.
      if (!account || account.credentialGeneration < credentialGeneration)
        this.forgetAccount(accountId);
    }
    this.#accountsById.clear();
    for (const account of accounts) this.putAccount(account);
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

  /** A new account appends. An update leaves an existing row in place. */
  public accounts(): ProviderAccount[] {
    return [...this.#accountsById.values()];
  }

  /** One current reading for each quota key. */
  public usageWindows(): ProviderAccountUsageWindow[] {
    return [...this.#windowsByKey.values()].map((held) => held.usageWindow);
  }
}

/** Accounts with an identity in the requested sections, in the registry's order. */
export function listedAccounts(
  accounts: readonly ProviderAccount[],
  sections: readonly ProviderSection[],
): readonly ListedProviderAccount[] {
  return accounts.flatMap((account) => {
    const section = sections.find((entry) => entry.provider === account.provider);
    return section ? (listedAccount(account, section) ?? []) : [];
  });
}

/** A quota row can only be drawn when the registry can name its account. */
export function listedAccountRegistry(
  registry: Pick<ProviderAccountListResponse, "accounts" | "usageWindows">,
  sections: readonly ProviderSection[],
): {
  readonly accounts: readonly ListedProviderAccount[];
  readonly usageWindows: readonly ProviderAccountUsageWindow[];
} {
  const accounts = listedAccounts(registry.accounts, sections);
  const named = new Set(accounts.map((account) => account.accountId));
  return {
    accounts,
    usageWindows: registry.usageWindows.filter((row) => named.has(row.accountId)),
  };
}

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
