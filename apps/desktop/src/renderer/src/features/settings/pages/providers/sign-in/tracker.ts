import type {
  ProviderAccountSignInRequest,
  ProviderAccountSignInResponse,
} from "@ai-sidekicks/contracts/provider/account/sign-in";

import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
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
  type ProviderSignInFlowState,
  type ProviderSignInStartOutcome,
} from "./flow.js";

const PROVIDER_SIGN_IN_FLOW_KEY = "brokered-sign-in";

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
  readonly cancelProviderSignIn: (attempt: ProviderAccountSignInResponse) => Promise<void>;
  readonly onFlowSettled: () => void;
}

/** A window follows its newest request. The service owns replacement and cancellation. */
export class ProviderSignInFlowTracker {
  readonly #options: ProviderSignInFlowTrackerOptions;
  readonly #changes = new Emitter<void>("sign-in flow change");
  readonly #flows = new GenerationLatch();
  readonly #early = new Map<string, ProviderSignInCompletion | ProviderSignInCodeRequest>();
  #previous: ProviderSignInStartOutcome | undefined;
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

  /** Ignore a double press on the same control, but always let another control start. */
  public start(target: ProviderAccountSignInRequest): void {
    const key = signInTargetKey(target);
    if (this.#isDisposed || runningSignInKey(this.#snapshot) === key) return;
    this.#early.clear();
    const claim = this.#flows.supersedeAndClaim(this, PROVIDER_SIGN_IN_FLOW_KEY);
    const { flow } = this.#snapshot;
    if (flow.kind === "live") this.#previous = flow;
    const refusalByTarget = new Map(this.#snapshot.refusalByTarget);
    const replaced = new Set(this.#snapshot.replaced);
    refusalByTarget.delete(key);
    replaced.delete(key);
    this.#publish({ flow: { kind: "starting", target }, refusalByTarget, replaced });
    void this.#options.startProviderSignIn(target).then(
      (outcome) => {
        if (!claim.isCurrent) {
          // An even newer start landed before this one received its attempt id.
          if (!this.#isDisposed && runningSignInKey(this.#snapshot) !== key) {
            this.#markReplaced(key);
          }
          return;
        }
        if (this.#previous !== undefined) {
          const previousKey = signInTargetKey(this.#previous.target);
          if (previousKey !== key) this.#markReplaced(previousKey);
          this.#previous = undefined;
        }
        const early = this.#early.get(outcome.attempt.attemptId);
        this.#early.clear();
        if (early?.kind === "signInCompleted") {
          claim.release();
          this.#settleEndedFlow(flowAfterSignInCompleted(early, target));
          return;
        }
        const pending = this.#snapshot.flow;
        const recovery = pending.kind === "starting" ? pending.recovery : undefined;
        this.#publish({ flow: recovery ? { ...outcome, recovery } : outcome, prompt: early });
      },
      (error: unknown) => {
        claim.settle(() => {
          this.#early.clear();
          const refusal = coerceToRefusal(error, "provider-account-sign-in", "sign-in-call-failed");
          const failure = readSignInFailure(refusal);
          // A refusal before the broker took its slot leaves the old attempt usable.
          const previous = this.#previous;
          this.#previous = undefined;
          if (previous === undefined) claim.release();
          if (failure !== undefined && previous === undefined) {
            this.#publish({ flow: { kind: "unfinished", target, ...failure }, prompt: undefined });
          } else {
            this.#publish({
              flow: previous ?? IDLE_PROVIDER_SIGN_IN_FLOW,
              prompt: previous === undefined ? undefined : this.#snapshot.prompt,
              refusalByTarget: new Map(this.#snapshot.refusalByTarget).set(key, refusal),
            });
          }
        });
      },
    );
  }

  /** End this window's attempt without leaving a failure on its row. */
  public cancel(): void {
    this.#cancelThen(() => undefined);
  }

  /** Restart a sign-in after its cancel has settled, unless a late success got there first. */
  public signInAgain(): void {
    const { flow } = this.#snapshot;
    if (flow.kind === "expired") this.start(flow.target);
    if (flow.kind === "live") this.#cancelThen(() => this.start(flow.target));
  }

  /** A lost notification cannot be reconstructed from the account's current health. */
  public noteSubscriptionReopened(): void {
    if (this.#isDisposed) return;
    const { flow } = this.#snapshot;
    if (this.#previous && !this.#previous.recovery) {
      this.#previous = { ...this.#previous, recovery: "reopened" };
    }
    if ((flow.kind === "starting" || "attempt" in flow) && !flow.recovery) {
      this.#publish({ flow: { ...flow, recovery: "reopened" } });
    }
  }

  /** The service wasn't waiting for this code. Another prompt or the end can still arrive. */
  public noteCodeNotFound(prompt: ProviderSignInCodeRequest): void {
    const { flow } = this.#snapshot;
    if (this.#isDisposed || this.#snapshot.prompt !== prompt || flow.kind !== "live") return;
    this.#publish({ flow: { ...flow, recovery: "codeNotSent" }, prompt: undefined });
  }

  /** Only the card for the named attempt can draw a code field. */
  public noteCodeRequested(prompt: ProviderSignInCodeRequest): void {
    if (this.#isDisposed) return;
    const { flow } = this.#snapshot;
    if ("attempt" in flow && flow.attempt.attemptId === prompt.attemptId) {
      this.#publish({ flow: { ...flow, recovery: undefined }, prompt });
    } else if (this.#previous?.attempt.attemptId === prompt.attemptId) {
      this.#previous = { ...this.#previous, recovery: undefined };
      this.#publish({ prompt });
    } else if (flow.kind === "starting") {
      this.#holdUntilStart(prompt);
    }
  }

  /** Correlate the tail by attempt id, including a completion that beat its start reply. */
  public noteSignInCompleted(completion: ProviderSignInCompletion): void {
    if (this.#isDisposed) return;
    if (this.#previous?.attempt.attemptId === completion.attemptId) {
      const key = signInTargetKey(this.#previous.target);
      this.#previous = undefined;
      if (completion.outcome === "failed" && runningSignInKey(this.#snapshot) !== key) {
        this.#markReplaced(key);
      }
      return;
    }
    const { flow } = this.#snapshot;
    if (flow.kind === "starting") {
      this.#holdUntilStart(completion);
      return;
    }
    if (!("attempt" in flow) || flow.attempt.attemptId !== completion.attemptId) return;
    // A pending restart still needs its cancel reply to issue the next start.
    if (flow.kind !== "canceling" || completion.outcome === "succeeded") {
      this.#flows.supersedeAll();
    }
    this.#settleEndedFlow(flowAfterSignInCompleted(completion, flow.target));
  }

  /** A settlement after the page is gone installs nothing. */
  public dispose(): void {
    this.#isDisposed = true;
    this.#flows.supersedeAll();
  }

  // Only the last event for an attempt matters. A completion closes any preceding prompt.
  #holdUntilStart(event: ProviderSignInCodeRequest | ProviderSignInCompletion): void {
    this.#early.delete(event.attemptId);
    this.#early.set(event.attemptId, event);
    if (this.#early.size > PROVIDER_QUOTA_PENDING_NOTIFICATION_CAP) {
      const oldest = this.#early.keys().next();
      if (!oldest.done) this.#early.delete(oldest.value);
    }
  }

  #markReplaced(key: string): void {
    this.#publish({ replaced: new Set(this.#snapshot.replaced).add(key) });
  }

  #cancelThen(afterEnded: () => void): void {
    const { flow } = this.#snapshot;
    if (this.#isDisposed || flow.kind !== "live") return;
    const { target, attempt } = flow;
    const round = this.#flows.currentClaim(this, PROVIDER_SIGN_IN_FLOW_KEY);
    this.#publish({ flow: { ...flow, kind: "canceling" } });
    void this.#options.cancelProviderSignIn(attempt).then(
      () => {
        round.settle(() => {
          this.#flows.supersedeAll();
          if (this.#snapshot.flow.kind === "canceling") {
            this.#settleEndedFlow(IDLE_PROVIDER_SIGN_IN_FLOW);
          }
          afterEnded();
        });
      },
      (error: unknown) => {
        round.settle(() => {
          if (this.#snapshot.flow.kind !== "canceling") return;
          const refusal = coerceToRefusal(error, "provider-account-sign-in", "cancel-failed");
          this.#publish({
            flow: { ...flow, recovery: this.#snapshot.flow.recovery },
            refusalByTarget: new Map(this.#snapshot.refusalByTarget).set(
              signInTargetKey(target),
              refusal,
            ),
          });
        });
      },
    );
  }

  #settleEndedFlow(flow: ProviderSignInFlowState): void {
    this.#publish({ flow, prompt: undefined });
    this.#options.onFlowSettled();
  }

  #publish(changes: Partial<ProviderSignInFlowTrackerSnapshot>): void {
    this.#snapshot = { ...this.#snapshot, ...changes };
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
