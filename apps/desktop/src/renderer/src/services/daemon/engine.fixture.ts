// The engine that plays a scenario, and the one frozen clock it plays it on: the only clock the
// renderer reads in fixture mode. `dispose()` is final; a later advance is dropped and reported on
// the tripwire, never delivered into a torn-down subscriber.
//
// The engine decides what is due; `event/delivery.fixture.ts` decides who gets it (fan-out,
// catch-up and the delivered log) and `held-reply-queue.fixture.ts` schedules parked replies, and
// the machine notices a settled reply pushes, against engine time. `advance`, the one reach that
// delivers, is guarded here by the disposed flag. Attaching a sink needs no guard, since
// `dispose()` clears the emitters.

import { ManualClock, RealClock, type Clock, type ScheduledHandle } from "#renderer/lib/clock.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { parseInstant } from "#renderer/lib/instant.js";
import { reportTripwire } from "#renderer/lib/tripwires/registry.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { DeliveredScenarioEvent } from "./session/log.fixture.js";
import { HeldReplyQueue, type ScenarioReplyOutcome } from "./held-reply-queue.fixture.js";
import {
  ScenarioDelivery,
  type ScenarioSink,
  type ScenarioSubscribeOptions,
} from "./event/delivery.fixture.js";
import type { ScenarioReplyFor } from "./scenario/reply.fixture.js";
import { sessionsOf, type Scenario } from "#fixtures/scenario.js";

/**
 * Scripted replies the engine holds waiting for the frozen clock. A held reply is one
 * in-flight request from one view, so a handful is the whole working set; the clock moves
 * only when a caller moves it, so past the cap the engine refuses the call rather than
 * parking it for a driver that will never release any of it.
 */
export const SCENARIO_PENDING_REPLY_CAP = 64;

/** Where a scenario's playback has got to. Rendered by the fixture picker. */
export interface ScenarioProgress {
  readonly scenarioId: string;
  readonly elapsedMs: number;
  readonly deliveredBeatCount: number;
  readonly totalBeatCount: number;
  readonly isComplete: boolean;
}

/** A machine notice as its stream's subscribers are handed it. */
export interface DeliveredNotice {
  /** The stream name it is pushed on. */
  readonly stream: string;
  readonly payload: unknown;
}

/** How a `ScenarioEngine` is built: the scenario to play. */
export interface ScenarioEngineOptions {
  readonly scenario: Scenario;
}

/** Plays one scenario on a frozen clock, delivering each beat to subscribers as it falls due. */
export class ScenarioEngine {
  readonly #scenario: Scenario;
  readonly #clock: ManualClock;
  readonly #history: readonly ScenarioEngine[];
  // Who is listening, and the record of what has landed.
  readonly #delivery = new ScenarioDelivery();
  readonly #heldReplies = new HeldReplyQueue(SCENARIO_PENDING_REPLY_CAP);
  // Notices parked on the clock, apart from replies so `pendingReplyCount` counts requests only.
  readonly #heldNotices = new HeldReplyQueue(SCENARIO_PENDING_REPLY_CAP);
  readonly #notices = new Emitter<DeliveredNotice>("scenario notice");
  // How many computed answers this playback has produced for each call name.
  readonly #computedRepliesByCall = new Map<string, number>();
  // Each write answered, with the call it answered, in settle order across every call.
  readonly #answeredWrites: { readonly call: string; readonly request: unknown }[] = [];
  #elapsedMs = 0;
  #deliveredBeatCount = 0;
  #disposed = false;

  public constructor(options: ScenarioEngineOptions, clock?: ManualClock) {
    this.#scenario = options.scenario;
    // Not `Date.parse`: it answers `NaN` for a start that is not an instant, so no beat would
    // ever be due. The epoch is a visibly wrong start; silence is an invisible one.
    const declaredStart = parseInstant(options.scenario.startedAtIso);
    this.#clock = clock ?? new ManualClock(declaredStart.epochMilliseconds ?? 0);
    // A historical session opens at its tail. It shares the launch clock, but keeps its own
    // cursors, log, subscribers and request history even while another session streams.
    this.#history = sessionsOf(options.scenario)
      .slice(1)
      .map((scenario) => {
        const session = new ScenarioEngine({ scenario }, this.#clock);
        session.#delivery.admitScriptedBeats(scenario.beats);
        session.#deliveredBeatCount = scenario.beats.length;
        return session;
      });
    if (this.#history.length) {
      // Open the live transcript just before its word stream, with the earlier rows in place.
      const beats = options.scenario.beats;
      const firstPiece = beats.findIndex((beat) => beat.event.piece);
      this.advance(beats[firstPiece - 1]?.atMs ?? 0);
    }
  }

  public get scenario(): Scenario {
    return this.#scenario;
  }

  /** A machine request uses the launch script. A grouped session request must name a member. */
  public sessionFor(sessionId: unknown): ScenarioEngine | undefined {
    if (sessionId === undefined || sessionId === this.#scenario.sessionId || !this.#history.length)
      return this;
    return this.#history.find((session) => session.scenario.sessionId === sessionId);
  }

  /** The frozen clock. Every app subsystem in fixture mode reads this one. */
  public get clock(): Clock {
    return this.#clock;
  }

  public get progress(): ScenarioProgress {
    return {
      scenarioId: this.#scenario.id,
      elapsedMs: this.#elapsedMs,
      deliveredBeatCount: this.#deliveredBeatCount,
      totalBeatCount: this.#scenario.beats.length,
      isComplete: this.#deliveredBeatCount >= this.#scenario.beats.length,
    };
  }

  /** Whether `dispose` has run; the bridge provider reads it as the composition's disposal. */
  public get isDisposed(): boolean {
    return this.#disposed;
  }

  /**
   * Subscribe to delivered beats. Returns an idempotent unsubscribe.
   *
   * Follow only by default, catch up, then follow on request, because the two are different
   * registered subscriptions (named in `services/daemon/session/event/streams.ts`). A disposed
   * engine catches nothing up, as a catch-up is a delivery; the sink still attaches.
   */
  public subscribe(sink: ScenarioSink, options?: ScenarioSubscribeOptions): Unsubscribe {
    return this.#delivery.subscribeToBeats(sink, options?.catchUp === true && !this.#disposed);
  }

  /**
   * The frames this playback has already delivered, in log order. Public so a read the daemon
   * derives from the log can be answered from it here too, instead of serving the opening state
   * for the whole playback.
   */
  public deliveredEvents(): readonly DeliveredScenarioEvent[] {
    return this.#delivery.deliveredEvents();
  }

  /**
   * Pace an interactive launch. The script, pending calls and renderer still read one manual
   * clock. The host wakes it for a paint or its nearest deadline and sleeps between them.
   */
  public play(): () => void {
    const host = new RealClock();
    let last = host.now();
    let handle: ScheduledHandle | undefined;
    let advancing = false;
    let active = true;
    const wake = (): void => {
      if (!active || advancing || this.#disposed) return;
      if (handle !== undefined) host.cancel(handle);
      else last = host.now();
      handle = undefined;
      if (this.#clock.pendingFrameCount) {
        handle = host.scheduleFrame(tick);
        return;
      }
      const delay = Math.min(
        this.#clock.nextTimeoutAt - this.#clock.now(),
        this.#nextDeliveryDelay(),
        ...this.#history.map((session) => session.#nextDeliveryDelay()),
      );
      if (Number.isFinite(delay)) {
        handle = host.scheduleTimeout(tick, Math.max(0, delay - (host.now() - last)));
      }
    };
    const tick = (): void => {
      handle = undefined;
      advancing = true;
      const now = host.now();
      this.advance(Math.max(0, now - last));
      this.runFrame();
      advancing = false;
      wake();
    };
    this.#clock.onScheduled = wake;
    wake();
    return () => {
      active = false;
      this.#clock.onScheduled = undefined;
      if (handle !== undefined) host.cancel(handle);
    };
  }

  /**
   * Advance the frozen clock and deliver every beat that falls due. After `dispose()` it drops
   * the advance and fires the tripwire, since a timer that outlives its pane is a real bug.
   */
  public advance(deltaMs: number): void {
    if (this.#disposed) {
      reportTripwire(
        "tick-after-teardown",
        `ScenarioEngine(${this.#scenario.id})`,
        `a scenario tick of ${String(deltaMs)}ms arrived after teardown; ` +
          `the engine dropped it rather than delivering into a disposed store`,
      );
      return;
    }
    const target = this.#elapsedMs + deltaMs;
    // The contiguous due prefix: stopping at the first beat not yet due keeps
    // `deliveredBeatCount` and the set actually delivered the same claim whatever order the
    // script is written in. A filter would skip an earlier beat and re-emit a later one.
    // The scan runs from the first undelivered beat to the first not yet due, so an advance never
    // copies the rest of the script.
    const beats = this.#scenario.beats;
    let dueEnd = this.#deliveredBeatCount;
    while ((beats[dueEnd]?.atMs ?? Number.POSITIVE_INFINITY) <= target) {
      dueEnd += 1;
    }
    const due = beats.slice(this.#deliveredBeatCount, dueEnd);
    this.#elapsedMs = target;
    for (const session of this.#history) session.#elapsedMs = target;
    this.#clock.advance(deltaMs);
    // Held replies are released before this advance's beats, so a caller cannot observe a beat
    // delivered by an advance whose own reply it is still waiting on. Notices follow replies,
    // since each is pushed by a reply that has already settled.
    this.#heldReplies.releaseThrough(this.#elapsedMs);
    this.#heldNotices.releaseThrough(this.#elapsedMs);
    for (const session of this.#history) {
      session.#heldReplies.releaseThrough(target);
      session.#heldNotices.releaseThrough(target);
    }
    if (due.length > 0) {
      this.#deliveredBeatCount += due.length;
      this.#delivery.admitScriptedBeats(due);
    }
  }

  /**
   * Run the frame callbacks armed on the frozen clock, as one painted frame runs a real clock's.
   * Never moves time; a driver calls it once per real frame, after that frame's advance, so the
   * beats due by then are delivered before the frame work that draws them. A disposed engine
   * runs nothing, as its window's tree is gone.
   */
  public runFrame(): void {
    if (this.#disposed) {
      return;
    }
    this.#clock.runFrame();
  }

  /** Frame callbacks armed on the frozen clock and not yet run. */
  public get pendingFrameCount(): number {
    return this.#clock.pendingFrameCount;
  }

  /**
   * Hold one scripted reply until the frozen clock has moved `afterMs` further. The request
   * parks and the clock stays put, so the loading state is observable and no beat is delivered
   * as a side effect of a request.
   *
   * Never rejects: the outcome says only that the reply came due, was abandoned or found the
   * backlog full, and `scripted/reply.fixture.ts` turns a due rejecting reply into a rejection,
   * since the wire's error shape is the bridge's vocabulary and not the engine's.
   */
  public holdReply(afterMs: number): Promise<ScenarioReplyOutcome> {
    if (this.#disposed) {
      return Promise.resolve("abandoned");
    }
    const dueAtMs = this.#elapsedMs + afterMs;
    return new Promise<ScenarioReplyOutcome>((resolve) => {
      if (!this.#heldReplies.hold(dueAtMs, resolve)) {
        resolve("backlog-full");
      } else {
        this.#clock.onScheduled?.();
      }
    });
  }

  /** Replies parked on the clock right now. Asserted by tests, read by diagnostics. */
  public get pendingReplyCount(): number {
    return this.#heldReplies.heldCount;
  }

  /**
   * The canned reply for one call, typed as that call's arm where the call is a known method, or
   * `undefined` if the scenario scripts none.
   */
  public replyFor<Call extends string>(call: Call): ScenarioReplyFor<Call> | undefined {
    return this.#scenario.replies.find(
      (reply): reply is ScenarioReplyFor<Call> => reply.call === call,
    );
  }

  /**
   * The ordinal of the computed answer about to be produced for `call`, from one.
   *
   * Lets a computed reply mint a distinct identity each time: two calls parked together are
   * released by one advance and read the same instant, so an instant cannot tell them apart.
   * Engine state, so the same calls in the same order get the same ordinals and a playback
   * stays replayable.
   */
  public nextComputedReplyOrdinal(call: string): number {
    const ordinal = this.readNextComputedReplyOrdinal(call);
    this.#computedRepliesByCall.set(call, ordinal);
    return ordinal;
  }

  /**
   * The ordinal the next computed answer for `call` will take, without taking it: for a stand-in
   * read that is no call, so the calls after it get the ordinals they would get without it.
   */
  public readNextComputedReplyOrdinal(call: string): number {
    return (this.#computedRepliesByCall.get(call) ?? 0) + 1;
  }

  /**
   * Record that the write `call` was answered for `request`. Read back by a computed reply through
   * {@link answeredRequests}, so a read can reflect a write the playback has already answered.
   */
  public recordAnsweredRequest(call: string, request: unknown): void {
    this.#answeredWrites.push({ call, request });
  }

  /**
   * The requests the writes in `calls` have been answered for in this playback, oldest first and
   * interleaved across the calls, so a read applies two writes that undo each other in the order
   * they landed.
   */
  public answeredRequests(...calls: readonly string[]): readonly unknown[] {
    return this.#answeredWrites
      .filter((answered) => calls.includes(answered.call))
      .map((answered) => answered.request);
  }

  /**
   * Push one machine notice once the frozen clock has moved `afterMs` further, or at once for no
   * delay. `composeAtDelivery` is asked for the notice when it comes due and answers `undefined`
   * for none. `false` when the backlog of parked notices is already at its cap. A disposed engine
   * pushes nothing.
   */
  public scheduleNotice(
    afterMs: number,
    composeAtDelivery: () => DeliveredNotice | undefined,
  ): boolean {
    if (this.#disposed) {
      return true;
    }
    const deliver = (): void => {
      const notice = composeAtDelivery();
      if (notice !== undefined) {
        this.#notices.emit(notice);
      }
    };
    if (afterMs <= 0) {
      deliver();
      return true;
    }
    const held = this.#heldNotices.hold(this.#elapsedMs + afterMs, (outcome) => {
      if (outcome === "due") {
        deliver();
      }
    });
    if (held) this.#clock.onScheduled?.();
    return held;
  }

  /**
   * Subscribe to the notices pushed on one stream, by the name a subscriber opened it under.
   * Returns an idempotent unsubscribe.
   */
  public subscribeToNotices(stream: string, deliver: (payload: unknown) => void): Unsubscribe {
    return this.#notices.subscribe((notice) => {
      if (notice.stream === stream) {
        deliver(notice.payload);
      }
    });
  }

  /**
   * Final. Later advances are dropped and reported; sinks are released and held replies abandoned,
   * since an unsettled promise would leave its view loading for the life of the window. A parked
   * notice is dropped, as nothing is left to hear it.
   */
  public dispose(): void {
    this.#disposed = true;
    for (const session of this.#history) session.dispose();
    this.#delivery.clear();
    this.#notices.clear();
    this.#heldReplies.abandonAll();
    this.#heldNotices.abandonAll();
  }

  #nextDeliveryDelay(): number {
    return (
      Math.min(
        this.#scenario.beats[this.#deliveredBeatCount]?.atMs ?? Number.POSITIVE_INFINITY,
        this.#heldReplies.nextDueAtMs,
        this.#heldNotices.nextDueAtMs,
      ) - this.#elapsedMs
    );
  }
}
