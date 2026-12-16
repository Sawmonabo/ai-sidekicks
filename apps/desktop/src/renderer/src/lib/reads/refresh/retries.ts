// One read's timed retries. Each failed read, whatever asked for it, counts once; while retries
// are left the next one is armed after the next wait, and after the last nothing is armed until
// the reading's own triggers (a reconnect, the window's return, a press) read again. A read that
// works clears the count. The waits are the ones every stream re-opens on, so a failed read and a
// failed re-open back off alike.

import { SERVICE_START_BACKOFF_MS } from "#shared/daemon/restart-backoff.js";
import type { Clock, ScheduledHandle } from "../../clock.js";

/**
 * The waits before each retry in a row of failures, in milliseconds: the first is at once, then
 * main's waits between starts of the service. A stream's re-opens repeat the last one.
 */
export const RETRY_WAITS_MS: readonly number[] = [0, ...SERVICE_START_BACKOFF_MS];

/**
 * How many times a failed read is retried by itself before it waits for an event: one retry after
 * each wait but the first, since a read that just failed is never retried at once.
 */
export const TIMED_RETRY_COUNT: number = RETRY_WAITS_MS.length - 1;

/** Where a failed read stands: still retried by itself, or with its own retries spent. */
export type RetryStanding = "retrying" | "spent";

/**
 * One read's timed retries. The reading reports each read's outcome; this arms the next timed
 * retry while retries are left and answers where the read stands, the one fact every view reads.
 */
export class ReadRetries {
  readonly #clock: Clock;
  /** Failed reads since one last worked; past {@link TIMED_RETRY_COUNT}, retries are spent. */
  #failuresInARow = 0;
  #waitHandle: ScheduledHandle | undefined;

  public constructor(clock: Clock) {
    this.#clock = clock;
  }

  /** Where the newest read stands, or `undefined` when it did not fail. */
  public get standing(): RetryStanding | undefined {
    if (this.#failuresInARow === 0) {
      return undefined;
    }
    return standingAfter(this.#failuresInARow);
  }

  /**
   * Note a failed read, a timed retry or one an event asked for alike. While retries are left,
   * `retry` runs after the next wait, replacing one already armed; once spent nothing is armed.
   */
  public noteFailed(retry: () => void): RetryStanding {
    this.#failuresInARow += 1;
    this.cancel();
    const standing = standingAfter(this.#failuresInARow);
    if (standing === "retrying") {
      this.#waitHandle = this.#clock.scheduleTimeout(() => {
        this.#waitHandle = undefined;
        retry();
      }, RETRY_WAITS_MS[this.#failuresInARow]!);
    }
    return standing;
  }

  /** Note a read that worked: the count starts over and no timed retry stays armed. */
  public noteRead(): void {
    this.#failuresInARow = 0;
    this.cancel();
  }

  /** Drop the timed retry, if one is armed, as the read's owner lets go of it. */
  public cancel(): void {
    if (this.#waitHandle !== undefined) {
      this.#clock.cancel(this.#waitHandle);
      this.#waitHandle = undefined;
    }
  }
}

function standingAfter(failuresInARow: number): RetryStanding {
  return failuresInARow > TIMED_RETRY_COUNT ? "spent" : "retrying";
}
