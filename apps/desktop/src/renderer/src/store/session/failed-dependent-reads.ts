// The reads a session's screen depends on beside `session.read` whose last pass failed, such as
// a transcript history read. The catch-up line above the composer says so until that read
// itself succeeds, and its `Try again` asks each one again.
//
// Held apart from the session store's state on purpose: a read landing re-establishes that
// state, and it must not clear a failure only the failed read can clear. Each reading reports
// its own outcome here and keeps no copy, so this is the one record of the fact.

import { createStore } from "zustand/vanilla";
import type { StoreApi } from "zustand/vanilla";

import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import { toReadableStore, type ReadableStore } from "../readable-store.js";

/** A read the session screen depends on: the one method that asks it again. */
export interface DependentRead {
  readonly requestRead: (reason: RefreshReason) => void;
}

/** Which dependent reads failed their last pass, in the order they failed. */
export interface FailedDependentReadsState {
  /** Whether this session or one of its dependent reads still has timed retries. */
  readonly isRetrying: boolean;
  readonly failedReads: readonly DependentRead[];
  /**
   * How many failed passes were recorded, a repeat of a read already failed included, so a
   * retry that fails again is a new failure.
   */
  readonly failedPassCount: number;
}

/** One session's record of its dependent reads that failed, and the way to ask them again. */
export class FailedDependentReads {
  readonly #retries = new Map<DependentRead | "session", ReadRetries>();
  readonly #store: StoreApi<FailedDependentReadsState> = createStore<FailedDependentReadsState>(
    () => ({ failedReads: [], failedPassCount: 0, isRetrying: false }),
  );

  /** The read-only face React subscribes to. */
  public get readable(): ReadableStore<FailedDependentReadsState> {
    return toReadableStore(this.#store);
  }

  /** Record that this read's last pass failed; a read failing again is listed once. */
  public markFailed(read: DependentRead, clock: Clock): void {
    this.#retry(read, clock, () => read.requestRead("timed-retry"));
    const { failedReads, failedPassCount } = this.#store.getState();
    this.#store.setState({
      failedReads: failedReads.includes(read) ? failedReads : [...failedReads, read],
      failedPassCount: failedPassCount + 1,
      isRetrying: this.#isRetrying(),
    });
  }

  /**
   * Forget this read: its pass succeeded, or the view that depended on it went away and the
   * window no longer depends on it.
   */
  public forget(read: DependentRead): void {
    const { failedReads } = this.#store.getState();
    if (!failedReads.includes(read)) {
      return;
    }
    this.#cancel(read);
    this.#store.setState({
      failedReads: failedReads.filter((failed) => failed !== read),
      isRetrying: this.#isRetrying(),
    });
  }

  /** Ask every failed read again, for a person's press on `Try again`. */
  public retryFailed(): void {
    for (const read of this.#store.getState().failedReads) {
      read.requestRead("user-request");
    }
  }

  /** Schedule the session's own read alongside any failed reads its screen depends on. */
  public retrySessionRead(clock: Clock, retry: () => void): void {
    this.#retry("session", clock, retry);
    this.#store.setState({ isRetrying: this.#isRetrying() });
  }

  /** Stop retrying a session read that landed or is no longer wanted. */
  public settleSessionRead(): void {
    this.#cancel("session");
    this.#store.setState({ isRetrying: this.#isRetrying() });
  }

  #retry(key: DependentRead | "session", clock: Clock, retry: () => void): void {
    const retries = this.#retries.get(key) ?? new ReadRetries(clock);
    this.#retries.set(key, retries);
    retries.noteFailed(retry);
  }

  #cancel(key: DependentRead | "session"): void {
    this.#retries.get(key)?.cancel();
    this.#retries.delete(key);
  }

  #isRetrying(): boolean {
    return [...this.#retries.values()].some((read) => read.standing === "retrying");
  }
}
