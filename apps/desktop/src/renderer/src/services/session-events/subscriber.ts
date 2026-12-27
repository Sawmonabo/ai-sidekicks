// The one thing in the renderer that subscribes to the bridge. Components subscribe to a store,
// and this feeds every store through `registry.enqueue`, the queue in front of the store's
// `applyBatch`; without it a session opened in a window receives nothing. It lives in `services/`
// because it must know both the registry and `daemon.subscribe`, and `store/` sits below
// `services/` so a store cannot reach a wire. `app/hooks/useSessionStoreRegistry.ts` composes it
// with the registry.
//
// - One apply path: it holds no store reference, so the queue is the only writer.
// - One subscription path: a session's wire subscription opens when the registry says the session
//   opened and closes when it closed, so it cannot outlive its store.
// - No lost open: `attach` binds every session already open before listening for changes.
// - No subscription without a read: a session's stream opens after the position its read placed
//   the window at, which the registry names (`subscribeToStreamOpenings`); until then the session
//   waits on that read, so the first stream already carries the resume position.
// - No session left unbound because the wire was away when it opened:
//   `failed-subscription-retry.ts` remembers failed opens, and sessions still waiting on their
//   read, and retries them on the returning edge. A read that fails with the wire still there
//   gets no such edge, so it gets the timed retries of any failed read.
// - No feed lost when it stops: a stream that ends after it opened is opened again from the
//   cursor of the last change it delivered, so the daemon catches up from there and nothing is
//   missed or applied twice. One that delivered since it opened is opened again through the
//   re-open waits (`reopen-backoff.ts`), so a stream that catches up and ends every time is not
//   opened in a loop; one that did not waits for the returning edge, so a stream the daemon keeps
//   ending never spins, and one the daemon refused is also tried again after a wait. A cursor the
//   daemon can no longer resolve is dropped and the session re-read instead. Nothing is drawn for
//   any of it: the service being unreachable is the status topic's to say.
//
// This class only consumes the returning edge; if it also produced it from its own opens, a
// window whose only session failed to bind could never retry. The edge is reported by
// `services/daemon/status.ts` from main's reading of the link, and by
// `services/transport/observed-subscription.ts`, which every daemon subscription goes through, so
// a window whose every stream ended with the service still sees it come back.
//
// Each session gets its own `session.event.subscribe`, and deliveries are still checked against
// that session because the stream comes from another process. A delivery is a frame: a batch of
// changes oldest first, or the far-behind frame. The daemon never drops a change for a slow
// reader; it reads each frame from its record at the reader's pace, and a stream too far behind
// the record's head is sent one frame with no changes, marked behind, carrying the head cursor.
// The stream is then closed and the store marked degraded, and its one repair read takes a
// snapshot, the session's record and the log's newest rows, which the store lays after the rows
// it holds, and reopens the stream after the newest of them, so nothing between the old position
// and the head is drawn, and nothing is drawn twice.
// Reading a frame is `services/daemon/session/event/payload.ts`. The four reads the endurance
// tier makes (`diagnostics-handle.ts`) are composed here and handed out as `diagnostics`.

import {
  SESSION_EVENT_CURSOR_UNRESOLVABLE_CODE,
  type EventCursor,
} from "@ai-sidekicks/contracts/session/id";
import type { TranscriptWindowReading } from "#renderer/lib/transcript-window-diagnostics.js";
import { describeSubscriptionEnd, type DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import type { FilePathRef, Unsubscribe } from "#shared/preload-api.js";
import { RealClock, type Clock } from "#renderer/lib/clock.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { transcriptWindowDiagnostics } from "#renderer/lib/transcript-window-diagnostics.js";
import { lossyStringify } from "#renderer/lib/wire/errors.js";
import { SESSION_EVENT_STREAM } from "#shared/daemon/streams.js";
import { readSessionId } from "../daemon/wire/identifiers.js";
import { openObservedSubscription } from "../transport/observed-subscription.js";
import { ReopenBackoff } from "../transport/reopen-backoff.js";
import { readSessionStreamFrame } from "../daemon/session/event/payload.js";
import { type PlatformBridge } from "../platform/bridge.js";
import { type HeldTranscriptReading, type SessionDiagnostics } from "./diagnostics-handle.js";
import { FailedSubscriptionRetry } from "./failed-subscription-retry.js";
import type {
  SessionStoreRegistry,
  SessionStreamOpening,
} from "#renderer/store/session/registry.js";

/** The source every diagnostic record this module captures names. */
const DIAGNOSTIC_SOURCE = "services/session-events";

/** Options for `SessionEventSubscriber`. */
export interface SessionEventSubscriberOptions {
  readonly registry: SessionStoreRegistry;
  readonly bridge: PlatformBridge;
  /** Times the waits before a stream that ended is opened again; the wall clock by default. */
  readonly clock?: Clock;
}

/** Binds each open session to its wire subscription and feeds the registry; see the header. */
export class SessionEventSubscriber {
  readonly #registry: SessionStoreRegistry;
  readonly #bridge: PlatformBridge;
  readonly #clock: Clock;
  readonly #bindingBySessionId = new Map<string, StreamBinding>();
  /** Where each open session's stream left off, where it delivered a change. */
  readonly #deliveredPositionBySessionId = new Map<string, DeliveredPosition>();
  /** Open sessions whose stream was bound once, so a later open is a resume. */
  readonly #resumingSessionIds = new Set<string>();
  /** Open sessions a failed first open marked `subscription-closed`, owed a re-pull on opening. */
  readonly #sessionIdsMarkedClosed = new Set<string>();
  readonly #appliedEventCountBySessionId = new Map<string, number>();
  /** Each open session's place in the re-open waits, from its stream's first end. */
  readonly #backoffBySessionId = new Map<string, ReopenBackoff>();
  readonly #releaseReadRetryBySessionId = new Map<string, Unsubscribe>();
  /** Which failed opens are remembered, and what one returning edge is worth. */
  readonly #retry: FailedSubscriptionRetry;
  readonly #diagnostics: SessionDiagnostics;
  #unsubscribeFromRegistry: Unsubscribe | undefined;
  #unsubscribeFromStreamOpenings: Unsubscribe | undefined;
  #unsubscribeFromReadFailures: Unsubscribe | undefined;
  #unsubscribeFromTransportReconnect: Unsubscribe | undefined;
  #unreadableDeliveryCount = 0;
  #droppedAfterCloseCount = 0;
  #attached = false;
  #disposed = false;

  public constructor(options: SessionEventSubscriberOptions) {
    this.#registry = options.registry;
    this.#bridge = options.bridge;
    this.#clock = options.clock ?? new RealClock();
    // Answered from here so the retry reaches a retained id and nothing else.
    this.#retry = new FailedSubscriptionRetry({
      isRetired: () => this.#disposed,
      isStillOpen: (sessionId) => this.#registry.has(sessionId),
      rebind: (sessionId) => {
        this.#bindSession(sessionId);
      },
    });
    this.#diagnostics = this.#buildDiagnostics();
  }

  /**
   * Starts binding: subscribes to the registry, then binds what is already open. That order
   * cannot drop a session, whereas sweeping first would leave a window in which an open goes
   * unobserved; the worst case is binding twice, and `#bindSession` is idempotent by session id.
   *
   * It also listens for where each session's read places its window, which is where its stream
   * opens, and for the reads that fail, and takes one subscription for the subscriber's whole life
   * to the transport's returning edge, which re-attempts sessions whose open threw. The signal
   * emits only on `unreachable → reachable`, so a window whose wire never went away pays nothing.
   * Idempotent, and a no-op once disposed.
   */
  public attach(): void {
    if (this.#disposed || this.#attached) {
      return;
    }
    this.#attached = true;
    this.#unsubscribeFromRegistry = this.#registry.subscribe((change) => {
      if (change.change === "opened") {
        this.#bindSession(change.sessionId);
        return;
      }
      this.#unbindSession(change.sessionId);
    });
    this.#unsubscribeFromStreamOpenings = this.#registry.subscribeToStreamOpenings((opening) => {
      this.#openStreamAt(opening);
    });
    this.#unsubscribeFromReadFailures = this.#registry.subscribeToReadFailures((sessionId) => {
      this.#askAgainForFailedRead(sessionId);
    });
    this.#unsubscribeFromTransportReconnect = this.#bridge.transportReconnect.subscribe(() => {
      this.#retry.runOnePass();
    });
    for (const sessionId of this.#registry.openSessionIds) {
      this.#bindSession(sessionId);
    }
  }

  /** What the endurance tier reads about this subscriber, frozen and read-only. */
  public get diagnostics(): SessionDiagnostics {
    return this.#diagnostics;
  }

  /** Sessions this subscriber holds a wire subscription for, in bind order. */
  public get boundSessionIds(): readonly string[] {
    return [...this.#bindingBySessionId.keys()];
  }

  /** Open sessions with no stream open, which could not open or waits on a read. */
  public get unboundSessionIds(): readonly string[] {
    return this.#retry.retainedSessionIds;
  }

  /** Binds re-attempted on a returning transport edge, whether or not they took. */
  public get retriedBindCount(): number {
    return this.#retry.retriedBindCount;
  }

  /** Events admitted to one session's apply chokepoint. Frozen once it closes. */
  public appliedEventCountFor(sessionId: string): number {
    return this.#appliedEventCountBySessionId.get(sessionId) ?? 0;
  }

  /**
   * Deliveries the wire made for a session that was no longer open. Counted rather than merely
   * dropped, because a stream still delivering into a closed session is an upstream leak. Mirrors
   * `ApplyQueue.droppedAfterDisposeCount`.
   */
  public get droppedAfterCloseCount(): number {
    return this.#droppedAfterCloseCount;
  }

  /**
   * What of the stream this console could not read: one per event whose type the census pairs with
   * another category. It is counted, not reported on the tripwire, which detects console
   * invariants; a payload shape is a wire fact, and a tripwire would report every event type the
   * console has not learned yet as a console defect.
   */
  public get unreadableDeliveryCount(): number {
    return this.#unreadableDeliveryCount;
  }

  /**
   * Releases every subscription this subscriber holds. Final and idempotent. Applied-event counts
   * survive so `diagnostics` stays readable.
   */
  public dispose(): void {
    if (this.#disposed) {
      return;
    }
    this.#disposed = true;
    this.#unsubscribeFromRegistry?.();
    this.#unsubscribeFromRegistry = undefined;
    this.#unsubscribeFromStreamOpenings?.();
    this.#unsubscribeFromStreamOpenings = undefined;
    this.#unsubscribeFromReadFailures?.();
    this.#unsubscribeFromReadFailures = undefined;
    this.#unsubscribeFromTransportReconnect?.();
    this.#unsubscribeFromTransportReconnect = undefined;
    for (const [sessionId, binding] of [...this.#bindingBySessionId]) {
      this.#releaseBinding(sessionId, binding);
    }
    for (const backoff of this.#backoffBySessionId.values()) {
      backoff.cancel();
    }
    this.#backoffBySessionId.clear();
    for (const release of this.#releaseReadRetryBySessionId.values()) {
      release();
    }
    this.#releaseReadRetryBySessionId.clear();
    // A retained id is a promise to re-attempt, and a disposed subscriber makes none.
    this.#retry.clear();
  }

  /**
   * Opens one session's stream through `openObservedSubscription`, which owns what an open proves
   * for the transport signal, so this class reports nothing itself. The stream opens after the
   * last change it delivered, else after the position the session's read placed the window at; a
   * session no read has placed yet asks for that read and waits for it.
   *
   * A throw is not re-raised: out of the registry callback it would reach a mount effect and take
   * the window down for a transport that was merely away. Instead the signal is told the wire is
   * unreachable (by `openObservedSubscription`) and the id is retained for the returning edge. A
   * first open also marks the store `subscription-closed`, so the session shows a named
   * degradation rather than a quiet projection that never moves; a resume does not, since the
   * store still holds everything delivered so far. The failure goes to the window's diagnostic
   * capture: it is a wire fact, not a broken invariant of this window. The store's cause is sticky
   * until a completed re-pull clears it, and a retry that opens asks for that re-pull. A session id
   * the daemon does not admit, such as a hand-typed route address, has no stream to open, so it is
   * marked closed and not retained.
   */
  #bindSession(sessionId: string, fromRead = false): void {
    if (this.#disposed || this.#bindingBySessionId.has(sessionId)) {
      return;
    }
    const wireSessionId = readSessionId(sessionId);
    if (wireSessionId === undefined) {
      this.#registry.markDegraded(sessionId, "subscription-closed");
      return;
    }
    const position =
      this.#deliveredPositionBySessionId.get(sessionId) ?? this.#readPositionFor(sessionId);
    if (position === undefined) {
      this.#awaitRead(sessionId);
      return;
    }
    const isResume = this.#resumingSessionIds.has(sessionId);
    const afterCursor = position.cursor;
    const binding: StreamBinding = {
      release: () => undefined,
      afterCursor,
      hasDelivered: false,
      awaitingCatchUp: isResume && !fromRead,
      isReleased: false,
      openedAt: this.#clock.now(),
    };
    // Held before the open, because a catch-up may deliver, and set the frame aside, before the
    // open returns.
    this.#bindingBySessionId.set(sessionId, binding);
    let release: Unsubscribe;
    try {
      release = openObservedSubscription(this.#bridge.transportReconnect, () =>
        this.#bridge.daemon.subscribe(
          SESSION_EVENT_STREAM,
          {
            sessionId: wireSessionId,
            ...(afterCursor === undefined ? {} : { afterCursor }),
            ...(binding.awaitingCatchUp ? { reportCatchUp: true } : {}),
          },
          (
            frame: unknown,
            attachments: readonly Uint8Array[],
            fileRefs?: Readonly<Record<string, FilePathRef>>,
          ) => {
            // A stream this class closed may still be mid-batch; its frames come again on the
            // stream that replaced it.
            if (binding.isReleased) {
              return;
            }
            this.#deliver(sessionId, binding, frame, attachments, fileRefs);
          },
          (end) => {
            this.#resumeEndedStream(sessionId, binding, end);
          },
        ),
      );
    } catch (subscriptionFailure: unknown) {
      this.#bindingBySessionId.delete(sessionId);
      this.#retry.retain(sessionId);
      if (!isResume) {
        this.#registry.markDegraded(sessionId, "subscription-closed");
        this.#sessionIdsMarkedClosed.add(sessionId);
      }
      recordWireFact(
        "subscription-open-failed",
        `session ${sessionId}: ${lossyStringify(subscriptionFailure)}`,
      );
      return;
    }
    binding.release = release;
    // A stream that ended or set a frame aside inside the open retained the session itself.
    if (this.#bindingBySessionId.get(sessionId) === binding) {
      this.#retry.forget(sessionId);
    }
    this.#resumingSessionIds.add(sessionId);
    if (this.#sessionIdsMarkedClosed.delete(sessionId)) {
      // The failed first open marked the store, and only a completed re-pull clears the mark.
      this.#registry.requestRefresh(sessionId, "subscribe");
    }
    if (binding.isReleased) {
      // Its own catch-up set a frame aside and opened the stream again; this one is spent.
      release();
    }
  }

  /**
   * A read placed this session's window: the stream opens after that position, replacing any
   * stream open after another one. A stream already open there that has delivered nothing is the
   * same stream, so it stays.
   */
  #openStreamAt(opening: SessionStreamOpening): void {
    const { sessionId } = opening;
    if (this.#disposed || !this.#registry.has(sessionId)) {
      return;
    }
    this.#settleRead(sessionId);
    this.#deliveredPositionBySessionId.set(sessionId, { cursor: opening.afterCursor });
    const binding = this.#bindingBySessionId.get(sessionId);
    if (binding !== undefined) {
      if (binding.afterCursor === opening.afterCursor && !binding.hasDelivered) {
        return;
      }
      this.#releaseBinding(sessionId, binding);
    }
    this.#backoffBySessionId.get(sessionId)?.cancel();
    this.#bindSession(sessionId, true);
  }

  /** The position the session's last read placed its window at, as the registry names it. */
  #readPositionFor(sessionId: string): DeliveredPosition | undefined {
    const position = this.#registry.streamPositionFor(sessionId);
    return position === undefined ? undefined : { cursor: position.afterCursor };
  }

  /**
   * A session with no stream and no placed window waits on its read: asked for here, and the
   * session retained so a returning edge asks again when the read could not reach the daemon.
   */
  #awaitRead(sessionId: string): void {
    this.#retry.retain(sessionId);
    this.#registry.requestRefresh(sessionId, "subscribe");
  }

  /** A first read or a repair failed. While the wire is away the returning edge asks instead. */
  #askAgainForFailedRead(sessionId: string): void {
    const reads = this.#registry.peek(sessionId)?.failedDependentReads;
    if (
      this.#disposed ||
      reads === undefined ||
      this.#registry.isGone(sessionId) ||
      this.#bridge.transportReconnect.reachability === "unreachable"
    ) {
      this.#settleRead(sessionId);
      return;
    }
    this.#releaseReadRetryBySessionId.set(sessionId, () => reads.settleSessionRead());
    reads.retrySessionRead(this.#clock, () => {
      if (this.#bridge.transportReconnect.reachability === "unreachable") {
        this.#settleRead(sessionId);
        return;
      }
      this.#registry.requestRefresh(sessionId, "timed-retry");
    });
  }

  #settleRead(sessionId: string): void {
    this.#releaseReadRetryBySessionId.get(sessionId)?.();
    this.#releaseReadRetryBySessionId.delete(sessionId);
  }

  /**
   * A stream that ended while the session was open: opened again after its last cursor, through
   * the re-open waits when it delivered since it opened and on the returning edge when it did
   * not. A refusal or a completion that came with no delivery is the daemon ending the stream with
   * the wire still there, so no returning edge may come: it is also tried again after a wait,
   * never at once. A refused position is handed to the session's read instead. None of it is
   * drawn.
   */
  #resumeEndedStream(sessionId: string, binding: StreamBinding, end: DaemonSubscriptionEnd): void {
    if (this.#disposed || this.#bindingBySessionId.get(sessionId) !== binding) {
      return;
    }
    binding.isReleased = true;
    this.#bindingBySessionId.delete(sessionId);
    recordWireFact("subscription-ended", `session ${sessionId}: ${describeSubscriptionEnd(end)}`);
    if (
      end.reason === "refused" &&
      end.refusal.data?.type === SESSION_EVENT_CURSOR_UNRESOLVABLE_CODE &&
      binding.afterCursor !== undefined
    ) {
      // The log no longer resolves that position, so no stream opens there again: the session's
      // read places the window elsewhere and the stream opens after it.
      this.#deliveredPositionBySessionId.delete(sessionId);
      this.#retry.retain(sessionId);
      this.#registry.refuseStreamCursor(sessionId, binding.afterCursor);
      return;
    }
    if (binding.hasDelivered) {
      const backoff = this.#backoffFor(sessionId);
      backoff.noteEnded(binding.openedAt);
      backoff.schedule(() => {
        this.#bindSession(sessionId);
      });
      return;
    }
    this.#retry.retain(sessionId);
    // A subscribe the client did not send would not be sent again, so it waits, as a failed link
    // does, for the returning edge.
    if (end.reason === "refused" || end.reason === "completed") {
      const backoff = this.#backoffFor(sessionId);
      backoff.skipImmediateReopen();
      backoff.schedule(() => {
        this.#bindSession(sessionId);
      });
    }
  }

  #unbindSession(sessionId: string): void {
    this.#settleRead(sessionId);
    // Dropped whether or not a subscription was taken; this bounds the retained set by the open
    // set.
    this.#retry.forget(sessionId);
    this.#deliveredPositionBySessionId.delete(sessionId);
    this.#resumingSessionIds.delete(sessionId);
    this.#sessionIdsMarkedClosed.delete(sessionId);
    this.#backoffBySessionId.get(sessionId)?.cancel();
    this.#backoffBySessionId.delete(sessionId);
    const binding = this.#bindingBySessionId.get(sessionId);
    if (binding !== undefined) {
      this.#releaseBinding(sessionId, binding);
    }
  }

  /** Closes one stream this class holds, so frames still in its batch are not handled. */
  #releaseBinding(sessionId: string, binding: StreamBinding): void {
    binding.isReleased = true;
    this.#bindingBySessionId.delete(sessionId);
    binding.release();
  }

  /**
   * Handles one delivered frame. A far-behind frame carries no changes: the stream is closed and
   * the store marked degraded (which the catching-up line reads) until the snapshot read that
   * repairs it lands.
   *
   * The refusal arm of `enqueue` covers a close race: emission iterates a snapshot of subscribers,
   * so a session closed mid-delivery still reaches this handler, and a throw here would break the
   * wire's subscription for every other session on it.
   */
  #deliver(
    sessionId: string,
    binding: StreamBinding,
    delivered: unknown,
    attachments: readonly Uint8Array[],
    fileRefs: Readonly<Record<string, FilePathRef>> | undefined,
  ): void {
    const frame = readSessionStreamFrame(delivered, attachments, fileRefs);
    if (frame.isBehind) {
      if (this.#registry.has(sessionId)) {
        this.#snapshotPastHead(sessionId, binding);
      }
      return;
    }
    // Only this session's events reach its store; another session's event has no store here and is
    // dropped without being counted as unreadable.
    const events = frame.events.filter((event) => event.sessionId === sessionId);
    this.#unreadableDeliveryCount += frame.unreadableEventCount;
    // An empty boundary advances neither the cursor nor the reconnect backoff.
    if (frame.resumeCursor !== undefined) {
      binding.hasDelivered = true;
      if (this.#registry.has(sessionId)) {
        this.#deliveredPositionBySessionId.set(sessionId, { cursor: frame.resumeCursor });
      }
    }
    const catchUp = binding.awaitingCatchUp ? { reachedHead: frame.caughtUp === true } : undefined;
    if (catchUp?.reachedHead) binding.awaitingCatchUp = false;
    if (events.length === 0 && !catchUp?.reachedHead) return;
    const refusal = this.#registry.enqueue(sessionId, events, catchUp);
    if (refusal !== undefined) {
      this.#droppedAfterCloseCount += 1;
      recordWireFact("delivery-after-close", `session ${sessionId}: ${refusal.code}`);
      return;
    }
    this.#appliedEventCountBySessionId.set(
      sessionId,
      this.appliedEventCountFor(sessionId) + events.length,
    );
  }

  /**
   * Takes a stream marked far behind its head past the changes it would have sent: the stream is
   * closed and its position forgotten, and the session told it lost the stream, so its snapshot
   * read lays the log's newest rows after the window and opens the stream again after them.
   * Retained meanwhile, so a returning edge asks again when that read could not reach the daemon.
   */
  #snapshotPastHead(sessionId: string, binding: StreamBinding): void {
    this.#releaseBinding(sessionId, binding);
    recordWireFact("stream-behind-snapshot", `session ${sessionId}`);
    this.#deliveredPositionBySessionId.delete(sessionId);
    this.#retry.retain(sessionId);
    this.#registry.loseStream(sessionId);
  }

  #backoffFor(sessionId: string): ReopenBackoff {
    let backoff = this.#backoffBySessionId.get(sessionId);
    if (backoff === undefined) {
      backoff = new ReopenBackoff(this.#clock);
      this.#backoffBySessionId.set(sessionId, backoff);
    }
    return backoff;
  }

  #buildDiagnostics(): SessionDiagnostics {
    return Object.freeze({
      openSessionIds: (): readonly string[] => this.#registry.openSessionIds,
      appliedEventCountFor: (sessionId: string): number => this.appliedEventCountFor(sessionId),
      boundSessionIds: (): readonly string[] => this.boundSessionIds,
      heldTranscriptFor: (sessionId: string): HeldTranscriptReading | null => {
        const transcript = this.#registry.peek(sessionId)?.snapshot().transcript;
        return transcript === undefined
          ? null
          : { eventCount: transcript.length, firstSequence: transcript[0]?.sequence ?? null };
      },
      transcriptWindowFor: (sessionId: string): TranscriptWindowReading | null =>
        transcriptWindowDiagnostics.readingFor(sessionId),
    });
  }
}

/**
 * One open stream: how to close it, the position it opened after, whether it delivered since it
 * opened, whether this class closed it, and when it opened.
 */
interface StreamBinding {
  release: Unsubscribe;
  readonly afterCursor: EventCursor | undefined;
  hasDelivered: boolean;
  awaitingCatchUp: boolean;
  isReleased: boolean;
  readonly openedAt: number;
}

/** Where a stream left off: the cursor a re-open resumes after, `undefined` for the log's start. */
interface DeliveredPosition {
  readonly cursor: EventCursor | undefined;
}

/** Capture a wire fact for diagnostics; it never reaches the screen or the tripwire. */
function recordWireFact(kind: string, detail: string): void {
  windowDiagnosticCapture.record({
    at: diagnosticStampAt(new RealClock()),
    severity: "warning",
    source: DIAGNOSTIC_SOURCE,
    kind,
    detail,
  });
}
