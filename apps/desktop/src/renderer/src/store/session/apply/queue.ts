// The write side of the console's scheduling: one queue, no interval. It accumulates events and
// drains them into the store's chokepoint on one frame boundary, so four streaming lanes cost one
// transition and one render. A window that draws no frames, as a hidden one on some systems does,
// still drains when the frame's fallback timeout runs out. `lib/reads/refresh/scheduler.ts` is
// the read half; the two share no symbol.
//
// It takes the clock as a dependency rather than reaching for `requestAnimationFrame`, so a test
// drives it on frozen time and `ManualClock.pendingCount === 0` after settle checks that no
// timer fires. `SessionStoreRegistry` constructs it in the running console; nothing else may
// arm a timer.
//
// It keeps its batch when `drain` throws and never lets the exception reach the clock, which
// removes a due callback before invoking it, so one escaping throw would drop every other
// session's pending drain. `dispose()` is terminal: a late event cannot re-arm a timer that
// outlives its pane.

import { type Clock, type ScheduledHandle } from "#renderer/lib/clock.js";
import type { SessionCatchUp } from "../state.js";
import type { ProjectedSessionEvent } from "../entities/vocabulary.js";

/**
 * How long a batch waits for a frame before it drains without one: one frame at 60 Hz, so a
 * window that draws frames drains on its frame, and one that draws none drains this late.
 */
export const APPLY_FRAME_FALLBACK_MS = 16;

/** The drain the queue performs. Exactly one call per frame that held events. */
export type ApplyDrain = (
  events: readonly ProjectedSessionEvent[],
  catchUp?: SessionCatchUp,
) => void;

/** Construction inputs for an `ApplyQueue`. */
export interface ApplyQueueOptions {
  readonly clock: Clock;
  readonly drain: ApplyDrain;
  /**
   * Called when `drain` throws; the batch is kept either way. Unlike `RefreshScheduler.onError`
   * it never re-throws: this drain runs inside a clock callback, and an escaping throw would
   * drop the other sessions' pending callbacks. The queue keeps the batch, counts the failure
   * and tells this sink.
   */
  readonly onDrainError?: (error: unknown) => void;
}

/** Coalesces a session's wire events into one drain per frame; see the file header. */
export class ApplyQueue {
  readonly #clock: Clock;
  readonly #drain: ApplyDrain;
  readonly #onDrainError: ((error: unknown) => void) | undefined;
  #buffer: ProjectedSessionEvent[] = [];
  /** Only the newest recovery in this batch owns the landing. Live changes may follow it. */
  #catchUp: SessionCatchUp | undefined;
  /** The frame a batch waits for, and the timeout that drains it if no frame comes first. */
  #armedHandles: readonly [ScheduledHandle, ScheduledHandle] | undefined;
  #drainCount = 0;
  #failedDrainCount = 0;
  #droppedAfterDisposeCount = 0;
  #disposed = false;

  public constructor(options: ApplyQueueOptions) {
    this.#clock = options.clock;
    this.#drain = options.drain;
    this.#onDrainError = options.onDrainError;
  }

  /** Drains performed. One per frame that held events; the coalescing assertion. */
  public get drainCount(): number {
    return this.#drainCount;
  }

  /**
   * Drains that threw and whose batch was kept. Counted because a drain that rejects a batch is
   * a defect below this queue, and an exception would cost the clock's whole pass.
   */
  public get failedDrainCount(): number {
    return this.#failedDrainCount;
  }

  /** Events waiting for the next drain. */
  public get pendingCount(): number {
    return this.#buffer.length;
  }

  /**
   * Events handed to a disposed queue. Dropping them is correct, but a subscription still
   * delivering into a closed session is an upstream leak.
   */
  public get droppedAfterDisposeCount(): number {
    return this.#droppedAfterDisposeCount;
  }

  /** Enqueue one event. Arms a single frame and its fallback timeout; never an interval. */
  public enqueue(event: ProjectedSessionEvent): void {
    this.enqueueAll([event]);
  }

  /** Enqueue many. Still one drain. */
  public enqueueAll(events: readonly ProjectedSessionEvent[], catchUp?: SessionCatchUp): void {
    if (events.length === 0 && !catchUp) {
      return;
    }
    if (this.#disposed) {
      this.#droppedAfterDisposeCount += events.length;
      return;
    }
    this.#buffer.push(...events);
    if (catchUp) this.#catchUp = catchUp;
    this.#arm();
  }

  /**
   * Drain now, synchronously; the teardown and test path. The batch leaves the buffer before the
   * drain runs so a re-entrant enqueue lands behind it, and returns in front of newer events if
   * the drain throws. The retry rides the next enqueue, so a failing drain cannot spin a loop.
   */
  public flush(): void {
    this.#disarm();
    if (this.#buffer.length === 0 && !this.#catchUp) {
      return;
    }
    const batch = this.#buffer;
    const catchUp = this.#catchUp;
    this.#catchUp = undefined;
    this.#buffer = [];
    try {
      this.#drain(batch, catchUp);
      this.#drainCount += 1;
    } catch (error) {
      this.#buffer = [...batch, ...this.#buffer];
      this.#catchUp ??= catchUp;
      this.#failedDrainCount += 1;
      this.#onDrainError?.(error);
    }
  }

  /**
   * Drop everything queued without draining, and keep taking events. For a store that took a new
   * base state: what is queued came from the stream that base replaces.
   */
  public discardPending(): void {
    this.#disarm();
    this.#catchUp = undefined;
    this.#buffer = [];
  }

  /** Drop everything queued without draining. Terminal: a later enqueue counts and drops. */
  public dispose(): void {
    this.#disposed = true;
    this.discardPending();
  }

  // Whichever of the two runs first drains, and the drain cancels the other.
  #arm(): void {
    if (this.#armedHandles !== undefined) {
      return;
    }
    const run = (): void => {
      this.flush();
    };
    this.#armedHandles = [
      this.#clock.scheduleFrame(run),
      this.#clock.scheduleTimeout(run, APPLY_FRAME_FALLBACK_MS),
    ];
  }

  #disarm(): void {
    for (const handle of this.#armedHandles ?? []) {
      this.#clock.cancel(handle);
    }
    this.#armedHandles = undefined;
  }
}
