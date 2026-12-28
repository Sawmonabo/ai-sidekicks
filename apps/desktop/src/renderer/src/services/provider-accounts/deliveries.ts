// Replay account and usage frames across a registry read so its snapshot cannot overwrite them.
// Account changes also invalidate active selections immediately.
// Sign-in events go straight to the attempt tracker, even during a read. No registry snapshot
// carries them, and several attempts can finish before React next renders.

import type {
  ProviderAccount,
  ProviderAccountId,
  ProviderAccountListResponse,
  ProviderAccountNotification,
  ProviderAccountUsageWindow,
} from "@ai-sidekicks/contracts/provider/account/record";

import type { Emitter } from "#renderer/lib/emitter.js";
import type { Clock } from "#renderer/lib/clock.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { PROVIDER_QUOTA_REFUSAL_ORIGIN } from "./refusals.js";
import { ProviderAccountNotificationHold } from "#renderer/store/provider-accounts/notification-hold.js";
import { ProviderAccountFold } from "#renderer/store/provider-accounts/fold.js";

/**
 * One brokered sign-in the provider reported finished, as the tail carried it. Derived from the
 * registered notification union so its members are the wire's own.
 */
export type ProviderSignInCompletion = Extract<
  ProviderAccountNotification,
  { kind: "signInCompleted" }
>;

/** A provider prompt, tied to a single attempt. Repeated prompts have separate identities. */
export type ProviderSignInCodeRequest = Extract<
  ProviderAccountNotification,
  { kind: "signInCodeRequested" }
>;

/** Each attempt tracker hears every event, even when a list read is in flight. */
export type ProviderSignInEvents = Emitter<
  ProviderSignInCodeRequest | ProviderSignInCompletion | { kind: "reopened" }
>;

/** An account change needs fresh readiness. Quota figures can stand alone. */
export type AccountChange = "accounts" | "usage";

/** Bindings still confirmed by the notification stream while a fresh list is pending. */
export type ContinuingAccounts = ReadonlyMap<ProviderAccountId, ContinuingSelection>;

/** What the reading hands over so a frame can reach a view without this module publishing. */
export interface ProviderAccountDeliverySink {
  readonly clock: Clock;
  readonly signIns: ProviderSignInEvents;
  /** Quotas stand alone. Account changes also need a fresh readiness reading. */
  readonly onChanged: (change: AccountChange) => void;
  /**
   * The hold overflowed and what it held has been applied live. The reply in flight describes an
   * older registry than the fold, so the reading takes a fresh read that supersedes it. Separate
   * from {@link onChanged} because it is a repair, not a render.
   */
  readonly onSupersededRead: () => void;
}

/**
 * One provider-account tail: the frames it carries and the order they reach the fold in. The hold
 * and the high-water diagnostic belong to the same open as the fold.
 */
export class ProviderAccountDeliveries {
  readonly #fold = new ProviderAccountFold();
  readonly #sink: ProviderAccountDeliverySink;
  readonly #hold = new ProviderAccountNotificationHold();
  #hasReportedHighWaterDrop = false;
  public readonly signIns: ProviderSignInEvents;

  public constructor(sink: ProviderAccountDeliverySink) {
    this.signIns = sink.signIns;
    this.#sink = sink;
  }

  /** Reconcile the complete list before applying notifications that crossed it. */
  public load(snapshot: ProviderAccountListResponse): void {
    this.#fold.replaceAccounts(snapshot.accounts);
    this.#fold.retainUsageWindows(snapshot.usageWindows);
    for (const usageWindow of snapshot.usageWindows) this.#mergeUsageWindow(usageWindow);
  }

  /** Only a complete list can pair an account change with the corresponding readiness. */
  public registry(
    readiness: ProviderAccountListResponse["readiness"],
  ): ProviderAccountListResponse {
    return { accounts: this.#fold.accounts(), usageWindows: this.#fold.usageWindows(), readiness };
  }

  /** A quota notification keeps the accounts and readiness of the last complete list together. */
  public withUsage(previous: ProviderAccountListResponse): ProviderAccountListResponse {
    return { ...previous, usageWindows: this.#fold.usageWindows() };
  }

  /** Renames and check timestamps do not invalidate a catalog while its list refreshes. */
  public identitiesMatch(previous: ProviderAccountListResponse): boolean {
    const accounts = this.#fold.accounts();
    return (
      accounts.length === previous.accounts.length &&
      accounts.every((account, index) => {
        const held = previous.accounts[index];
        return (
          held !== undefined && sameSignIn(held, account) && held.isDefault === account.isDefault
        );
      })
    );
  }

  /** A pin survives a default change. A follower needs the same unambiguous default too.
   * Each change can only remove proof until the next complete list. */
  public continuingAccounts(
    previous: ProviderAccountListResponse,
    prior: ContinuingAccounts | undefined,
    moved?: ProviderAccount,
  ): ContinuingAccounts {
    const current = new Map(this.#fold.accounts().map((row) => [row.accountId, row]));
    if (moved) current.set(moved.accountId, moved);
    const defaults = Array.from(current.values()).filter((row) => row.isDefault);
    const retained = new Map<ProviderAccountId, ContinuingSelection>();
    for (const held of previous.accounts) {
      const row = current.get(held.accountId);
      if (!row || (prior && !prior.has(held.accountId)) || !sameSignIn(held, row)) continue;
      const follows =
        held.isDefault &&
        row.isDefault &&
        prior?.get(row.accountId) !== "pinned" &&
        !defaults.some(
          (other) => other.provider === row.provider && other.accountId !== row.accountId,
        );
      retained.set(row.accountId, follows ? "default" : "pinned");
    }
    return retained;
  }

  /** Begin holding, for a registry read that is about to go out. */
  public beginHold(): void {
    this.#hold.begin();
  }

  /** Apply frames in order, identifying any account change even among quota updates. */
  public releaseHold(): AccountChange | undefined {
    let change: AccountChange | undefined;
    for (const notification of this.#hold.release()) {
      const next = this.#applyNotification(notification);
      if (next === "accounts" || !change) change = next;
    }
    return change;
  }

  /**
   * Delivers one notification off the tail: it moves the fold now, or is held until the opening
   * read lands.
   */
  public deliver(notification: ProviderAccountNotification): void {
    if (
      this.#hold.isHolding &&
      notification.kind !== "signInCodeRequested" &&
      notification.kind !== "signInCompleted"
    ) {
      this.#holdAcrossSeedRead(notification);
      return;
    }
    const change = this.#applyNotification(notification);
    if (change) this.#sink.onChanged(change);
  }

  /** Merges one reading, and says so once if the monotonicity guard had to hold it. */
  #mergeUsageWindow(usageWindow: ProviderAccountUsageWindow): boolean {
    const disposition = this.#fold.mergeUsageWindow(usageWindow);
    if (disposition !== "dropped-below-high-water" || this.#hasReportedHighWaterDrop) {
      return disposition === "stored";
    }
    this.#hasReportedHighWaterDrop = true;
    // Consumption does not fall inside one window, so the higher reading stands; the drop is a
    // wire fact for diagnostics, recorded once.
    windowDiagnosticCapture.record({
      at: diagnosticStampAt(this.#sink.clock),
      severity: "warning",
      source: PROVIDER_QUOTA_REFUSAL_ORIGIN,
      kind: "dropped-below-high-water",
      detail:
        `account ${usageWindow.accountId} limit "${usageWindow.limitId}" reported ` +
        `${String(usageWindow.usedPercent)}% used inside a window already observed higher`,
    });
    return false;
  }

  /** Holds one notification across the opening read, or takes the overflow's way out. */
  #holdAcrossSeedRead(notification: ProviderAccountNotification): void {
    if (this.#hold.hold(notification) === "held") {
      // Reapply the full row over the reply later. Invalidate a changed sign-in now,
      // even if a slow or superseded list read is still holding this frame.
      if (notification.kind === "accountChanged" || notification.kind === "accountRemoved") {
        this.#applyNotification(notification);
        this.#sink.onChanged("accounts");
      }
      return;
    }
    // Overflowed: apply what is held plus the overflowing frame, then ask for a read that
    // supersedes the one in flight. Nothing is dropped.
    this.releaseHold();
    this.#applyNotification(notification);
    this.#sink.onSupersededRead();
  }

  /**
   * Applies one notification to the fold and says whether anything moved. Every kind is a state
   * update, not a delta: a changed account is written whole, and a removed one takes its readings
   * with it because a quota row for a departed account cannot be labeled.
   */
  #applyNotification(notification: ProviderAccountNotification): AccountChange | undefined {
    switch (notification.kind) {
      case "accountChanged":
        this.#fold.putAccount(notification.account);
        return "accounts";
      case "accountRemoved":
        this.#fold.forgetAccount(notification.accountId);
        return "accounts";
      case "usageWindowUpdated":
        return this.#mergeUsageWindow(notification.window) ? "usage" : undefined;
      case "signInCodeRequested":
      case "signInCompleted":
        this.signIns.emit(notification);
        return undefined;
    }
  }
}

type ContinuingSelection = "pinned" | "default";

function sameSignIn(before: ProviderAccount, now: ProviderAccount): boolean {
  return (
    before.accountId === now.accountId &&
    before.provider === now.provider &&
    before.credentialGeneration === now.credentialGeneration &&
    before.healthState === now.healthState
  );
}
