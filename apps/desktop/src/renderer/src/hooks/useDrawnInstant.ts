import { useCallback, useEffect, useState, useSyncExternalStore } from "react";

import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { ForwardingClock } from "#renderer/lib/forwarding-clock.js";
import { useLatestRef } from "./useLatestRef.js";

/**
 * The epoch milliseconds a view draws against, read again when the drawn records change.
 * Each view names its next visible change, or Infinity to stop, on the window's shared timer.
 */
export function useDrawnInstant(
  source: Clock,
  drawn: readonly unknown[],
  nextChangeAt: (instant: number) => number,
  roundReading: (now: number) => number = (now) => now,
): number {
  // Each mount has its own forwarding clock. Share the clock behind those pins, while
  // still honoring a caller's directly supplied clock and a replacement's new epoch.
  const subscribe = useCallback(
    (changed: () => void) =>
      source instanceof ForwardingClock ? source.onReplacement(changed) : () => undefined,
    [source],
  );
  const readClock = (): Clock => (source instanceof ForwardingClock ? source.currentClock : source);
  const clock = useSyncExternalStore(subscribe, readClock, readClock);
  const [reading, setReading] = useState(() => ({ clock, drawn, instant: clock.now() }));
  if (reading.clock !== clock) {
    setReading({ clock, drawn, instant: clock.now() });
  } else if (
    reading.drawn.length !== drawn.length ||
    reading.drawn.some((record, index) => record !== drawn[index])
  ) {
    // A new record may arrive after a long interval with no visible clock.
    setReading({ clock, drawn, instant: Math.max(reading.instant, clock.now()) });
  }
  const { instant } = reading;
  const wakeAt = nextChangeAt(instant);
  const round = useLatestRef(roundReading);
  useEffect(() => {
    if (!Number.isFinite(wakeAt)) return undefined;
    return DisplayTimer.forClock(clock).wakeAt(wakeAt, (now) => {
      const landedAt = Math.max(wakeAt, round.current(now));
      setReading((current) =>
        current.clock === clock && landedAt > current.instant
          ? { ...current, instant: landedAt }
          : current,
      );
    });
  }, [clock, wakeAt, round]);
  return instant;
}

// Whole-second figures share a bucket. A sparse list wakes only at its own next
// deadline, so a running command need not redraw thousands of unchanged ages.
class DisplayTimer {
  static readonly #byClock = new WeakMap<Clock, DisplayTimer>();
  readonly #clock: Clock;
  readonly #pending = new Map<number, Emitter<number>>();
  #armed: { readonly deadline: number; readonly handle: ScheduledHandle } | undefined;

  private constructor(clock: Clock) {
    this.#clock = clock;
  }

  public static forClock(clock: Clock): DisplayTimer {
    let timer = DisplayTimer.#byClock.get(clock);
    if (!timer) {
      timer = new DisplayTimer(clock);
      DisplayTimer.#byClock.set(clock, timer);
    }
    return timer;
  }

  public wakeAt(deadline: number, wake: (now: number) => void): (() => void) | undefined {
    const now = this.#clock.now();
    if (deadline <= now) {
      wake(now);
      return undefined;
    }
    let listeners = this.#pending.get(deadline);
    if (!listeners) {
      listeners = new Emitter<number>("display deadline");
      this.#pending.set(deadline, listeners);
      if (!this.#armed || deadline < this.#armed.deadline) this.#arm(deadline);
    }
    const unsubscribe = listeners.subscribe(wake);
    return () => {
      unsubscribe();
      if (listeners.hasSinks || this.#pending.get(deadline) !== listeners) return;
      this.#pending.delete(deadline);
      if (this.#armed?.deadline === deadline) this.#armNext();
    };
  }

  #armNext(): void {
    let earliest = Infinity;
    for (const deadline of this.#pending.keys()) earliest = Math.min(earliest, deadline);
    this.#arm(earliest);
  }

  #arm(deadline: number): void {
    if (this.#armed) this.#clock.cancel(this.#armed.handle);
    this.#armed = undefined;
    if (!Number.isFinite(deadline)) return;
    const handle = this.#clock.scheduleTimeout(
      () => {
        this.#armed = undefined;
        // After sleep the same reading catches up every deadline that passed.
        const now = this.#clock.now();
        const due: Emitter<number>[] = [];
        for (const [at, listeners] of this.#pending) {
          if (at > now) continue;
          this.#pending.delete(at);
          due.push(listeners);
        }
        this.#armNext();
        for (const listeners of due) listeners.emit(now);
      },
      Math.max(0, deadline - this.#clock.now()),
    );
    this.#armed = { deadline, handle };
  }
}
