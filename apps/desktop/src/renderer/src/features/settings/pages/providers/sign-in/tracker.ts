import type { ProviderAccountSignInRequest } from "@ai-sidekicks/contracts/provider/account/sign-in";

import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse, type NarrowedRefusal, type Refusal } from "#renderer/lib/refusal/contract.js";
import type {
  ProviderSignInCodeRequest,
  ProviderSignInCompletion,
} from "#renderer/services/provider-accounts/deliveries.js";
import { PROVIDER_QUOTA_PENDING_NOTIFICATION_CAP } from "#renderer/store/provider-accounts/notification-hold.js";
import { readSignInFailure } from "#renderer/services/provider-accounts/refusal-details.js";
import {
  IDLE_PROVIDER_SIGN_IN_FLOW,
  flowAfterSignInCompleted,
  signInTargetKey,
  type ProviderAccountSignInCancelCall,
  type ProviderSignInFlowState,
  type ProviderSignInStartOutcome,
} from "./flow.js";

const START_LIMIT_CODE = "sign-in-start-limit";

/** A new start needs room to correlate its reply and any earlier notifications. */
export const SIGN_IN_START_LIMIT: NarrowedRefusal<typeof START_LIMIT_CODE> = refuse(
  "provider-account-sign-in",
  START_LIMIT_CODE,
  "Wait for a sign-in request to finish",
);

/** The active attempt and what each other control has to say about its last attempt. */
export interface ProviderSignInFlowTrackerSnapshot {
  readonly flow: ProviderSignInFlowState;
  readonly prompt: ProviderSignInCodeRequest | undefined;
  readonly refusalByTarget: ReadonlyMap<string, Refusal>;
  readonly replaced: ReadonlySet<string>;
}

/** The start and cancel calls, and the registry refresh after an attempt ends. */
export interface ProviderSignInFlowTrackerOptions {
  readonly startProviderSignIn: (
    target: ProviderAccountSignInRequest,
  ) => Promise<ProviderSignInStartOutcome>;
  readonly cancelProviderSignIn: ProviderAccountSignInCancelCall;
  readonly onFlowSettled: () => void;
}

/** A window follows its newest request. The service owns replacement and cancellation. */
export class ProviderSignInFlowTracker {
  readonly #options: ProviderSignInFlowTrackerOptions;
  readonly #changes = new Emitter<void>("sign-in flow change");
  readonly #openings: Opening[] = [];
  // A hidden card can still finish. Keep its request and ID, never its challenge or code.
  readonly #latest = new Map<string, Opening>();
  readonly #early = new Map<string, ProviderSignInCompletion | ProviderSignInCodeRequest>();
  #active: ActiveAttempt | undefined;
  #snapshot: ProviderSignInFlowTrackerSnapshot = {
    flow: IDLE_PROVIDER_SIGN_IN_FLOW,
    prompt: undefined,
    refusalByTarget: new Map(),
    replaced: new Set(),
  };
  #isDisposed = false;

  public constructor(options: ProviderSignInFlowTrackerOptions) {
    this.#options = options;
  }

  public get isDisposed(): boolean {
    return this.#isDisposed;
  }

  public snapshot(): ProviderSignInFlowTrackerSnapshot {
    return this.#snapshot;
  }

  public subscribe(sink: () => void): Unsubscribe {
    return this.#changes.subscribe(sink);
  }

  /** Admit each start before calling the service, including when another reply is outstanding. */
  public start(target: ProviderAccountSignInRequest): void {
    const key = signInTargetKey(target);
    if (this.#isDisposed || runningSignInKey(this.#snapshot) === key) return;
    const refusalByTarget = this.#withoutRefusal(key);
    const replaced = new Set(this.#snapshot.replaced);
    replaced.delete(key);
    if (this.#openings.length >= PROVIDER_QUOTA_PENDING_NOTIFICATION_CAP) {
      refusalByTarget.set(key, SIGN_IN_START_LIMIT);
      this.#publish({ refusalByTarget, replaced }, this.#snapshot.flow);
      return;
    }
    const opening = { target };
    this.#latest.delete(key);
    this.#latest.set(key, opening);
    if (this.#latest.size > PROVIDER_QUOTA_PENDING_NOTIFICATION_CAP) {
      // Starts still awaiting a reply need their correlation even as newer calls finish.
      for (const [olderKey, request] of this.#latest) {
        if (request.attemptId === undefined) continue;
        this.#latest.delete(olderKey);
        break;
      }
    }
    if (this.#active && !this.#visibleOpening()) {
      // If this card returns after a refusal, its browser handoff has already happened.
      this.#active.flow = { ...this.#active.flow, hasShownChallenge: true };
      this.#active.restart = false;
    }
    this.#openings.push(opening);
    this.#publish({ refusalByTarget, replaced });
    void this.#options.startProviderSignIn(target).then(
      (outcome) => this.#opened(opening, outcome),
      (error: unknown) => this.#refused(opening, error),
    );
  }

  /** End this window's attempt without leaving a failure on its row. */
  public cancel(): void {
    this.#cancel(false);
  }

  /** A late success settles a requested restart without starting another flow. */
  public signInAgain(): void {
    const { flow } = this.#snapshot;
    if (flow.kind === "expired") this.start(flow.target);
    if (flow.kind === "live") this.#cancel(true);
  }

  /** A lost notification cannot be reconstructed from the account's current health. */
  public noteSubscriptionReopened(): void {
    if (this.#isDisposed) return;
    if (!this.#active && !this.#visibleOpening()) return;
    for (const opening of this.#openings) opening.reopened = true;
    if (this.#active) {
      // A lost cancel reply must leave the person a way to ask again.
      this.#active = {
        ...this.#active,
        flow: { ...this.#active.flow, kind: "live", recovery: "reopened" },
      };
    }
    this.#publish();
  }

  /** The service wasn't waiting for this code. Another prompt or the end can still arrive. */
  public noteCodeNotFound(prompt: ProviderSignInCodeRequest): void {
    const active = this.#active;
    if (this.#isDisposed || active?.prompt !== prompt || active.flow.kind !== "live") return;
    active.flow = { ...active.flow, recovery: "codeNotSent" };
    active.prompt = undefined;
    this.#publish();
  }

  /** Only the card for the named attempt can draw a code field. */
  public noteCodeRequested(prompt: ProviderSignInCodeRequest): void {
    if (this.#isDisposed) return;
    const active = this.#active;
    if (active?.flow.attempt.attemptId === prompt.attemptId) {
      active.flow = { ...active.flow, recovery: undefined };
      active.prompt = prompt;
      this.#publish();
    } else if (this.#visibleOpening()) {
      this.#holdUntilStart(prompt);
    }
  }

  /** Correlate the tail by attempt id, including a completion that beat its start reply. */
  public noteSignInCompleted(completion: ProviderSignInCompletion): void {
    if (this.#isDisposed) return;
    if (this.#active?.flow.attempt.attemptId === completion.attemptId) {
      this.#end(this.#active, completion);
      return;
    }
    for (const [key, request] of this.#latest) {
      if (request.attemptId === completion.attemptId) {
        this.#endHidden(key, completion);
        return;
      }
    }
    if (this.#openings.length > 0) this.#holdUntilStart(completion);
  }

  /** A settlement after the page is gone installs nothing. */
  public dispose(): void {
    this.#isDisposed = true;
    this.#active = undefined;
    this.#openings.length = 0;
    this.#latest.clear();
    this.#early.clear();
  }

  // An accepted start replaces only its predecessors. A newer request may still fail,
  // in which case this attempt and any prompt it received must be available again.
  #opened(opening: Opening, outcome: ProviderSignInStartOutcome): void {
    if (this.#isDisposed) return;
    const key = signInTargetKey(opening.target);
    opening.attemptId = outcome.attempt.attemptId;
    const early = this.#early.get(opening.attemptId);
    this.#early.delete(opening.attemptId);
    const index = this.#openings.indexOf(opening);
    if (index < 0) return;
    this.#openings.splice(index, 1);
    if (opening.displaced) {
      if (this.#latest.get(key) === opening && early?.kind === "signInCompleted") {
        this.#endHidden(key, early);
      }
      return;
    }
    // Earlier calls still count against the limit until their own replies arrive.
    for (const previous of this.#openings.slice(0, index)) previous.displaced = true;
    const replaced = new Set(this.#snapshot.replaced);
    replaced.delete(key);
    const active: ActiveAttempt = {
      flow: opening.reopened ? { ...outcome, recovery: "reopened" } : outcome,
      prompt: early?.kind === "signInCodeRequested" ? early : undefined,
      restart: false,
    };
    this.#active = active;
    if (early?.kind === "signInCompleted") {
      this.#end(active, early, replaced);
    } else {
      this.#publish({ refusalByTarget: this.#withoutRefusal(key), replaced });
    }
  }

  #withoutRefusal(key: string): Map<string, Refusal> {
    const remaining = new Map(this.#snapshot.refusalByTarget);
    remaining.delete(key);
    for (const [target, refusal] of remaining) {
      if (refusal === SIGN_IN_START_LIMIT) remaining.delete(target);
    }
    return remaining;
  }

  #refused(opening: Opening, error: unknown): void {
    const { target } = opening;
    const key = signInTargetKey(target);
    const isLatest = this.#latest.get(key) === opening;
    if (isLatest) this.#latest.delete(key);
    const index = this.#openings.indexOf(opening);
    if (index < 0) return;
    this.#openings.splice(index, 1);
    if (opening.displaced) return;
    // A late start refusal cannot describe a newer request or a restored live card's cancel.
    if (!isLatest || (this.#active && signInTargetKey(this.#active.flow.target) === key)) {
      this.#publish();
      return;
    }
    const refusal = coerceToRefusal(error, "provider-account-sign-in", "sign-in-call-failed");
    const failure = readSignInFailure(refusal);
    if (failure && !this.#active && !this.#visibleOpening()) {
      this.#publish({}, { kind: "unfinished", target, ...failure });
      return;
    }
    const refusalByTarget = this.#withoutRefusal(key);
    refusalByTarget.set(key, refusal);
    this.#publish({ refusalByTarget });
  }

  #visibleOpening(): Opening | undefined {
    return this.#openings.findLast((request) => !request.displaced);
  }

  #endHidden(key: string, completion: ProviderSignInCompletion): void {
    this.#latest.delete(key);
    const replaced = new Set(this.#snapshot.replaced);
    if (completion.outcome === "failed") replaced.add(key);
    else replaced.delete(key);
    this.#publish({ refusalByTarget: this.#withoutRefusal(key), replaced }, this.#snapshot.flow);
    this.#options.onFlowSettled();
  }

  // A completion closes any preceding prompt. Other windows share this notification stream.
  #holdUntilStart(event: ProviderSignInCodeRequest | ProviderSignInCompletion): void {
    if (this.#early.get(event.attemptId)?.kind === "signInCompleted") return;
    this.#early.delete(event.attemptId);
    this.#early.set(event.attemptId, event);
    if (this.#early.size > PROVIDER_QUOTA_PENDING_NOTIFICATION_CAP) {
      const oldest = this.#early.keys().next();
      if (!oldest.done) this.#early.delete(oldest.value);
    }
  }

  #cancel(restart: boolean): void {
    const { flow } = this.#snapshot;
    if (this.#isDisposed || flow.kind !== "live" || !this.#active) return;
    const active: ActiveAttempt = {
      ...this.#active,
      flow: { ...flow, kind: "canceling" },
      restart,
    };
    this.#active = active;
    const key = signInTargetKey(flow.target);
    this.#publish({ refusalByTarget: this.#withoutRefusal(key) });
    void this.#options.cancelProviderSignIn({ attemptId: flow.attempt.attemptId }).then(
      (answer) => {
        if (this.#active !== active) return;
        switch (answer.status) {
          case "settling":
            // A retry can recover the outcome if the final notification was lost.
            active.flow = { ...active.flow, kind: "live", recovery: "settling" };
            active.prompt = undefined;
            this.#publish();
            return;
          case "completed":
            this.#end(active, answer);
            return;
          case "canceled":
            this.#end(active, { outcome: "canceled" });
            return;
          case "notFound":
            this.#end(active);
            return;
        }
      },
      (error: unknown) => {
        if (this.#active !== active) return;
        active.flow = { ...active.flow, kind: "live" };
        active.restart = false;
        const superseded = this.#openings.some(
          (item) => !item.displaced && signInTargetKey(item.target) === key,
        );
        if (superseded) return;
        const refusal = coerceToRefusal(error, "provider-account-sign-in", "cancel-failed");
        const refusalByTarget = new Map(this.#snapshot.refusalByTarget);
        refusalByTarget.set(key, refusal);
        this.#publish({ refusalByTarget });
      },
    );
  }

  #end(
    active: ActiveAttempt,
    completion?: Pick<ProviderSignInCompletion, "outcome" | "failureReason">,
    replaced = this.#snapshot.replaced,
  ): void {
    const { target } = active.flow;
    const key = signInTargetKey(target);
    const isLatest = this.#latest.get(key)?.attemptId === active.flow.attempt.attemptId;
    if (isLatest) this.#latest.delete(key);
    this.#active = undefined;
    const ended = completion
      ? flowAfterSignInCompleted(completion, target)
      : IDLE_PROVIDER_SIGN_IN_FLOW;
    if (isLatest && completion?.outcome === "failed" && this.#visibleOpening()) {
      replaced = new Set(replaced).add(key);
    }
    this.#publish({ refusalByTarget: this.#withoutRefusal(key), replaced }, ended);
    this.#options.onFlowSettled();
    // An unknown result may have succeeded. Refresh and leave the next start to the person.
    if (
      active.restart &&
      completion &&
      completion.outcome !== "succeeded" &&
      !this.#visibleOpening()
    ) {
      this.start(target);
    }
  }

  #publish(
    changes: Partial<Pick<ProviderSignInFlowTrackerSnapshot, "refusalByTarget" | "replaced">> = {},
    ended: ProviderSignInFlowState = IDLE_PROVIDER_SIGN_IN_FLOW,
  ): void {
    const opening = this.#visibleOpening();
    if (this.#openings.length === 0) this.#early.clear();
    const flow: ProviderSignInFlowState = opening
      ? {
          kind: "starting",
          target: opening.target,
          ...(opening.reopened && { recovery: "reopened" as const }),
        }
      : (this.#active?.flow ?? ended);
    const prompt = opening ? undefined : this.#active?.prompt;
    this.#snapshot = { ...this.#snapshot, ...changes, flow, prompt };
    this.#changes.emit();
  }
}

/** The row holding the live sign-in, including while its start or cancel is outstanding. */
export function runningSignInKey(snapshot: ProviderSignInFlowTrackerSnapshot): string | undefined {
  const { flow } = snapshot;
  return flow.kind === "starting" || flow.kind === "live" || flow.kind === "canceling"
    ? signInTargetKey(flow.target)
    : undefined;
}

interface Opening {
  readonly target: ProviderAccountSignInRequest;
  reopened?: boolean;
  attemptId?: string;
  displaced?: boolean;
}

interface ActiveAttempt {
  flow: Extract<ProviderSignInFlowState, { kind: "live" | "canceling" }>;
  prompt: ProviderSignInCodeRequest | undefined;
  restart: boolean;
}
