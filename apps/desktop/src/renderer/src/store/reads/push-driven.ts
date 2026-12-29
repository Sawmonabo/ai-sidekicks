// A read that a push signal refreshes, and never a poll. It renders nothing, so it sits in
// `store/` below the features that use it. Five rules: subscribe before reading, so no update
// lands in the gap; treat the signal as opaque, answering a push with a fresh read; coalesce
// every refresh through `RefreshScheduler`; serialize, so no stale reply wins; and replace the
// value in place, never returning a loaded view to its loading shape (`not-loaded` is entered
// at construction and after an open that succeeded following a refusal).
//
// `dispose()` is terminal: it releases the subscription, disposes the scheduler and abandons
// the read in flight. The read body receives that round's signal; a read that ignores it still
// has its answer discarded. The clock is injected, so tests run on frozen time.
//
// A `subscribe` that throws synchronously would take the view down from a mount effect, and
// the installed stub preload bridge implements every daemon method by throwing. So the open
// catches it, settles `failed` with the thrower's words, and requests no read, since a value
// fetched behind a subscription that never opened could never be refreshed.
//
// A refused open is not the end of the read. "Started" means the subscription handle and
// nothing else, so a trigger (repair, focus, reconnect, a person asking again) re-attempts the
// open and success clears the refusal. `#opening` is the single flight, because a seam may
// signal synchronously from inside its own `subscribe`. `dispose()` beats all of it.
//
// A read built to retry its failures by itself takes its timed retries (`ReadRetries`) through the
// scheduler, and its `failed` arm says whether it is still retrying or its retries are spent. A
// value that was read but is partly failed is shown as read and counts as a failed read all the
// same, so its retries go on until a read comes back whole or they are spent, and its `loaded` arm
// says where they stand.
import type { Unsubscribe } from "#shared/preload-api.js";

import { Emitter } from "#renderer/lib/emitter.js";
import { type ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import {
  RefreshScheduler,
  type RefreshReason,
  type RefreshSchedulerOptions,
} from "#renderer/lib/reads/refresh/scheduler.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { type ReadRound } from "#renderer/lib/reads/scope.js";
import { SUBSCRIBE_FAILED } from "#renderer/lib/reads/failure-codes.js";
import { keepStandingRefusal } from "#renderer/lib/reads/refresh/standing-refusal.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";

/**
 * What a push-driven read has to show. Total; every arm renders something. `retryStanding` is
 * present only on a read built to retry its failures by itself, and on `loaded` only while its
 * value is partly failed.
 */
export type PushDrivenReadState<TValue> =
  | { readonly kind: "not-loaded" }
  | { readonly kind: "loaded"; readonly value: TValue; readonly retryStanding?: RetryStanding }
  | {
      readonly kind: "failed";
      readonly refusal: ExtendedRefusal;
      readonly retryStanding?: RetryStanding;
    };

/** Options for a `PushDrivenRead`. */
export interface PushDrivenReadOptions<TValue> extends Pick<
  RefreshSchedulerOptions,
  "clock" | "immediateInitialSubscribe"
> {
  /**
   * Performs the read. Rejections become the `failed` arm, never a silent empty.
   *
   * The signal is the round's: it aborts when a newer read supersedes this one and when the
   * model is disposed. The scheduler's reasons distinguish an explicit user request from
   * automatic refreshes even when both arrived in the same batch.
   */
  readonly read: (signal: AbortSignal, reasons: readonly RefreshReason[]) => Promise<TValue>;
  /**
   * Opens the change subscription. Called before the first read is requested. The callback
   * takes no payload on purpose: a push is answered with a fresh read.
   */
  readonly subscribe: (onChangeSignal: () => void) => Unsubscribe;
  /** Names this read in a refusal, so a failure says which read failed. */
  readonly origin: string;
  /**
   * Whether a failed read or open is retried by itself on the retry waits before it waits for an
   * event. Absent, a failure waits for an event at once.
   */
  readonly shouldRetryFailedReads?: boolean;
  /**
   * Whether a value that was read still counts as a failed read for the timed retries, as a reply
   * one of whose parts failed does; the value is shown all the same. Absent, every value read
   * counts as a read that worked.
   */
  readonly isPartlyFailed?: (value: TValue) => boolean;
}

/**
 * One wire read, kept current by a push signal.
 *
 * A class rather than a hook body because it owns a subscription, a scheduler and a teardown.
 * {@link usePushDrivenRead} is the React binding and holds nothing.
 */
export class PushDrivenRead<TValue> {
  readonly #options: PushDrivenReadOptions<TValue>;
  readonly #changes = new Emitter<void>("push-driven read");
  #scheduler: RefreshScheduler | undefined;
  #readsBeforePause = 0;
  /** The timed retries, on a read built to retry its failures by itself. */
  readonly #retries: ReadRetries | undefined;
  #state: PushDrivenReadState<TValue> = { kind: "not-loaded" };
  #unsubscribe: Unsubscribe | undefined;
  #opening = false;
  #disposed = false;

  public constructor(options: PushDrivenReadOptions<TValue>) {
    this.#options = options;
    this.#retries =
      options.shouldRetryFailedReads === true ? new ReadRetries(options.clock) : undefined;
    this.#scheduler = this.#createScheduler();
  }

  /** The current state. Stable by identity between changes, so a selector can compare. */
  public get state(): PushDrivenReadState<TValue> {
    return this.#state;
  }

  /** Reads actually performed. The coalescing assertion, counted rather than inferred. */
  public get readCount(): number {
    return this.#readsBeforePause + (this.#scheduler?.performCount ?? 0);
  }

  /**
   * Whether a subscription is held, the model's only reading of "started". Two readings of one
   * fact is how a refused open left a model that believed it had started while holding nothing.
   */
  public get isSubscribed(): boolean {
    return this.#unsubscribe !== undefined;
  }

  /**
   * Whether {@link dispose} has run. `dispose()` is terminal, so a holder that re-mounts the
   * same instance (React's second strict-mode mount) uses this to recognize the corpse and open
   * a fresh model; `isSubscribed` cannot tell it from a model nobody has started.
   */
  public get isDisposed(): boolean {
    return this.#disposed;
  }

  /** Subscribe to state changes. Returns an idempotent unsubscribe. */
  public onChange(listener: () => void): Unsubscribe {
    return this.#changes.subscribe(listener);
  }

  /**
   * Opens the subscription and requests the first read, in that order.
   *
   * Idempotent while the subscription is held, since strict mode mounts an effect twice and a
   * second subscription would double every refresh. Not idempotent after a refused open, which
   * is how a re-mounting view gets its subscription back.
   */
  public start(): void {
    this.#open("subscribe");
  }

  /**
   * Asks for a read, taking the subscription first where it is not held. Repeated calls inside
   * the coalescing window cost one read.
   */
  public refresh(reason: RefreshReason): void {
    if (!this.#scheduler) {
      return;
    }
    if (this.#unsubscribe === undefined) {
      this.#open(reason);
      return;
    }
    this.#scheduler.request(reason);
  }

  /** A hidden view keeps its snapshot. Its next trigger after resuming opens a fresh read. */
  public setPaused(paused: boolean): void {
    if (this.#disposed) return;
    if (!paused) {
      this.#scheduler ??= this.#createScheduler();
    } else {
      this.#stop();
    }
  }

  /** Release the subscription and the scheduler. Terminal. */
  public dispose(): void {
    this.#disposed = true;
    this.#stop();
  }

  #stop(): void {
    const scheduler = this.#scheduler;
    if (!scheduler) return;
    this.#readsBeforePause += scheduler.performCount;
    this.#scheduler = undefined;
    this.#retries?.cancel();
    scheduler.dispose();
    this.#releaseSubscription();
  }

  #createScheduler(): RefreshScheduler {
    const scheduler = new RefreshScheduler({
      clock: this.#options.clock,
      immediateInitialSubscribe:
        this.#readsBeforePause === 0 && this.#options.immediateInitialSubscribe === true,
      perform: (reasons, round) => this.#performRead(reasons, round),
      // A conversion failure can reach this handler after the read has been abandoned.
      onError: (error) => {
        if (scheduler === this.#scheduler) this.#settleFailed(this.#refusalFor(error), []);
      },
    });
    return scheduler;
  }

  /**
   * Takes the subscription, then requests the read the caller came for. The handle is stored
   * only once `subscribe` has returned it, so a seam signaling synchronously from inside its
   * own subscribe re-enters holding nothing, which `#opening` catches.
   */
  #open(reason: RefreshReason): void {
    const scheduler = this.#scheduler;
    if (!scheduler || this.#opening || this.#unsubscribe !== undefined) {
      return;
    }
    this.#opening = true;
    try {
      const release = this.#options.subscribe(() => {
        if (scheduler === this.#scheduler) this.refresh("terminal-event");
      });
      if (scheduler !== this.#scheduler) {
        // Stopped from inside the subscribe call. Only here can the just-handed handle close.
        release();
        return;
      }
      this.#unsubscribe = release;
    } catch (subscriptionFailure: unknown) {
      if (scheduler !== this.#scheduler) return;
      // Cleared ahead of the `finally` so a listener answering this refusal with a synchronous
      // `refresh()` reaches `#open`, not the guard.
      this.#opening = false;
      this.#settleFailed(
        coerceToRefusal(subscriptionFailure, this.#options.origin, SUBSCRIBE_FAILED),
        [reason],
      );
      return;
    } finally {
      this.#opening = false;
    }
    if (this.#state.kind === "failed") {
      // The subscription is live again, so the refusal beside it is no longer true.
      // `not-loaded` because no value is held; the read requested below fills it.
      this.#settle({ kind: "not-loaded" });
    }
    scheduler.request(reason);
  }

  /** Close whatever subscription is open, at most once. Safe with none. */
  #releaseSubscription(): void {
    const release = this.#unsubscribe;
    this.#unsubscribe = undefined;
    release?.();
  }

  async #performRead(reasons: readonly RefreshReason[], round: ReadRound): Promise<void> {
    try {
      const value = await this.#options.read(round.signal, reasons);
      // The round, not `#disposed` alone: disposal aborts the round, and so does a newer read.
      if (round.signal.aborted) {
        return;
      }
      let retryStanding: RetryStanding | undefined;
      if (this.#options.isPartlyFailed?.(value) === true) {
        retryStanding = this.#retries?.noteFailed(() => {
          this.refresh("timed-retry");
        });
      } else {
        this.#retries?.noteRead();
      }
      this.#settle(
        retryStanding === undefined
          ? { kind: "loaded", value }
          : { kind: "loaded", value, retryStanding },
      );
    } catch (error) {
      if (round.signal.aborted) {
        // An abandoned read has no failure to report; its view is gone or already rendering a
        // newer answer.
        return;
      }
      this.#settleFailed(this.#refusalFor(error), reasons);
    }
  }

  /**
   * Settles `failed`, leaving the standing refusal in place where nothing new failed, and arms the
   * next timed retry while the read has retries left.
   */
  #settleFailed(refusal: ExtendedRefusal, reasons: readonly RefreshReason[]): void {
    const retryStanding = this.#retries?.noteFailed(() => {
      this.refresh("timed-retry");
    });
    const state = this.#state;
    const standing = state.kind === "failed" ? state : undefined;
    const kept = keepStandingRefusal(standing?.refusal, refusal, reasons);
    if (
      standing !== undefined &&
      kept === standing.refusal &&
      retryStanding === standing.retryStanding
    ) {
      return;
    }
    this.#settle(
      retryStanding === undefined
        ? { kind: "failed", refusal: kept }
        : { kind: "failed", refusal: kept, retryStanding },
    );
  }

  #settle(next: PushDrivenReadState<TValue>): void {
    this.#state = next;
    this.#changes.emit();
  }

  #refusalFor(error: unknown): ExtendedRefusal {
    return coerceToRefusal(error, this.#options.origin);
  }
}
