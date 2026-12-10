// The waits between re-opens of one daemon stream. A stream that ends after it delivered is opened
// again at once, then after growing waits while each re-opened stream ends at once, so a stream
// that delivers and ends every time is not opened in a loop; one that stays open a while starts the
// waits over. Every stream the renderer keeps open re-opens through this one rule, on the waits a
// failed read is tried again on (`lib/reads/refresh/retries.ts`), the last repeating.

import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { RETRY_WAITS_MS } from "#renderer/lib/reads/refresh/retries.js";

/** How long a stream stays open before its end starts the re-open waits over, in milliseconds. */
export const REOPEN_SETTLED_MS = 10_000;

/** One stream's place in the waits: how many re-opens ran in a row, and the one waiting now. */
export class ReopenBackoff {
  readonly #clock: Clock;
  /** Re-opens in a row since a stream last stayed open {@link REOPEN_SETTLED_MS}. */
  #reopensInARow = 0;
  #waitHandle: ScheduledHandle | undefined;

  public constructor(clock: Clock) {
    this.#clock = clock;
  }

  /** Note that a stream opened at `openedAt` ended now; one that lasted starts the waits over. */
  public noteEnded(openedAt: number): void {
    if (this.#clock.now() - openedAt >= REOPEN_SETTLED_MS) {
      this.#reopensInARow = 0;
    }
  }

  /** Skip the wait of none, for a re-open after an open that just threw. */
  public skipImmediateReopen(): void {
    this.#reopensInARow = Math.max(this.#reopensInARow, 1);
  }

  /**
   * Run `reopen` after the next wait: at once when that wait is none. Nothing while a wait is
   * already pending, so two ends in a row schedule one re-open.
   */
  public schedule(reopen: () => void): void {
    if (this.#waitHandle !== undefined) {
      return;
    }
    const waitMs = RETRY_WAITS_MS[Math.min(this.#reopensInARow, RETRY_WAITS_MS.length - 1)]!;
    this.#reopensInARow += 1;
    if (waitMs === 0) {
      reopen();
      return;
    }
    this.#waitHandle = this.#clock.scheduleTimeout(() => {
      this.#waitHandle = undefined;
      reopen();
    }, waitMs);
  }

  /** Drop the pending re-open, if one is waiting. */
  public cancel(): void {
    if (this.#waitHandle !== undefined) {
      this.#clock.cancel(this.#waitHandle);
      this.#waitHandle = undefined;
    }
  }
}
