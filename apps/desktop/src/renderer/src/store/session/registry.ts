// Who owns a session store's life. A store needs an owner outside React: one created during render
// is created again on a discarded pass, and every event applied to the discarded one is gone. What
// one open session is made of lives in `store/session/open/entry.ts`; this module owns the set:
// which sessions are open, who is told when it changes, and which entry a delivery reaches.
//
// Two opens of one session are one store: `open` is idempotent by session id, since two stores
// would each hold half the stream. It reads no wire; the composition root supplies `read`, which
// keeps `store/` below `services/` in the import direction.

import type { EventCursor } from "@ai-sidekicks/contracts/session/id";

import { RefusalError, refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { ProjectedSessionEvent } from "./entities/vocabulary.js";
import {
  OpenSessionEntry,
  type OpenSessionEntryOptions,
  type SessionFirstRead,
  type SessionStreamPosition,
} from "./open/entry.js";
import type { RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import { isRaisedAgainOnReplay, type SessionDegradedCause } from "./degradation.js";
import type { SessionStore } from "./store.js";
import type { DismissedSessionNotices } from "./open/dismissed-notices.js";

/** The origin every refusal this module raises names. */
export const SESSION_REGISTRY_ORIGIN = "session-store-registry";

/** What happened to the set of open sessions. */
export interface SessionRegistryChange {
  readonly sessionId: string;
  readonly change: "opened" | "closed";
}

/** Where one open session's stream opens, named each time a read or a rejoined tail moves it. */
export interface SessionStreamOpening extends SessionStreamPosition {
  readonly sessionId: string;
}

/** The set of open sessions in one window; owns each session's entry and routes deliveries. */
export class SessionStoreRegistry {
  readonly #options: OpenSessionEntryOptions;
  readonly #entriesBySessionId = new Map<string, OpenSessionEntry>();
  readonly #changes = new Emitter<SessionRegistryChange>("session registry change");
  // Apart from `#changes`, whose listeners re-render on any change of the open set.
  readonly #streamOpenings = new Emitter<SessionStreamOpening>("session stream opening");
  readonly #readFailures = new Emitter<string>("session read failure");
  // The open set as an array, rebuilt only when the set changes. Load-bearing:
  // `useSyncExternalStore` re-renders while consecutive reads differ by `Object.is`, so a getter
  // spreading the map per call would spin forever. Every mutation pairs with
  // `#forgetOpenSessionIds`.
  #openSessionIdsSnapshot: readonly string[] | undefined = undefined;
  #disposed = false;

  public constructor(options: OpenSessionEntryOptions) {
    this.#options = options;
  }

  /**
   * Open a session, or return the store it already has, so a second view joins the first one's
   * store rather than starting a rival projection. Throws a `RefusalError` once disposed.
   */
  public open(sessionId: string): SessionStore {
    return this.#openEntry(sessionId).store;
  }

  /**
   * Marks an open session shown on one screen until the returned call; a session no mark holds
   * keeps a bounded share of its log and drops its failed sends' lines. Throws a `RefusalError`
   * for a session that is not open.
   */
  public markOnScreen(sessionId: string): Unsubscribe {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      // The caller is owed the call that ends the mark, so a refusal travels as a throw.
      throw new RefusalError(this.#sessionNotOpen(sessionId, "mark on screen"));
    }
    const endMark = entry.markOnScreen();
    return () => {
      endMark();
      this.#closeWhenGoneAndUnseen(sessionId, entry);
    };
  }

  /**
   * Open a session, or take the one already open, and say how its first read settles; a session
   * that answers it no longer exists closes again unless a screen shows it. Throws a
   * `RefusalError` once disposed, as `open` does.
   */
  public async openAndRead(sessionId: string): Promise<SessionFirstRead> {
    const entry = this.#openEntry(sessionId);
    const settlement = await entry.firstRead();
    this.#closeWhenGoneAndUnseen(sessionId, entry);
    return settlement;
  }

  /** Whether an open session's last read was refused because the session no longer exists. */
  public isGone(sessionId: string): boolean {
    return this.#entriesBySessionId.get(sessionId)?.isGone ?? false;
  }

  /** The store for an open session, or `undefined`. Never opens one as a side effect. */
  public peek(sessionId: string): SessionStore | undefined {
    return this.#entriesBySessionId.get(sessionId)?.store;
  }

  /** The notice banners the person put away in an open session, or `undefined`. */
  public dismissedNoticesFor(sessionId: string): DismissedSessionNotices | undefined {
    return this.#entriesBySessionId.get(sessionId)?.dismissedNotices;
  }

  /** Whether a session is open. */
  public has(sessionId: string): boolean {
    return this.#entriesBySessionId.has(sessionId);
  }

  /** How many sessions are open. An assertion seam for tests; views read `openSessionIds`. */
  public get openCount(): number {
    return this.#entriesBySessionId.size;
  }

  /**
   * Open sessions in the order they were opened. The same array comes back until a session opens
   * or closes, so a React subscription can read it directly.
   */
  public get openSessionIds(): readonly string[] {
    this.#openSessionIdsSnapshot ??= [...this.#entriesBySessionId.keys()];
    return this.#openSessionIdsSnapshot;
  }

  /**
   * Close a session: drop its queued events, disarm its scheduler, forget its
   * store. Returns whether anything was open. Idempotent.
   */
  public close(sessionId: string): boolean {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      return false;
    }
    entry.dispose();
    this.#entriesBySessionId.delete(sessionId);
    this.#forgetOpenSessionIds();
    this.#changes.emit({ sessionId, change: "closed" });
    return true;
  }

  /**
   * Hand wire events to a session's apply queue. Returns a refusal rather than throwing when the
   * session is not open: a late delivery for a just-closed session is ordinary, and a throw
   * would break the bridge's own subscription.
   */
  public enqueue(sessionId: string, events: readonly ProjectedSessionEvent[]): Refusal | undefined {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      return this.#sessionNotOpen(sessionId, "apply events to");
    }
    entry.applyQueue.enqueueAll(events);
    return undefined;
  }

  /** Drain a session's queue now, without waiting for its frame. */
  public flush(sessionId: string): Refusal | undefined {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      return this.#sessionNotOpen(sessionId, "flush");
    }
    entry.applyQueue.flush();
    return undefined;
  }

  /**
   * Raise a degraded cause on one session's store, from outside the apply path (a read that
   * failed, a subscription that never opened). The subscriber that observes those
   * (`services/session-events/subscriber.ts`) holds no store by design, so the
   * cause travels through the registry like an event does. Answers with a refusal, not a throw,
   * when the session is not open, for `enqueue`'s reason.
   */
  public markDegraded(sessionId: string, cause: SessionDegradedCause): Refusal | undefined {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      return this.#sessionNotOpen(sessionId, "mark degraded");
    }
    entry.store.markDegraded(cause);
    return undefined;
  }

  /**
   * Where an open session's stream opens, as the last read or rejoined tail that moved it named
   * it, or `undefined` when none has, or the session is not open.
   */
  public streamPositionFor(sessionId: string): SessionStreamPosition | undefined {
    return this.#entriesBySessionId.get(sessionId)?.streamPosition;
  }

  /** Ask for a re-read of one session, through its scheduler. Never a direct read. */
  public requestRefresh(sessionId: string, reason: RefreshReason): Refusal | undefined {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      return this.#sessionNotOpen(sessionId, "refresh");
    }
    entry.refreshScheduler.request(reason);
    return undefined;
  }

  /**
   * Tell a session its stream can no longer be followed, as when the daemon marked it far behind
   * its head, so the session is marked degraded and takes a snapshot read. Answers with a refusal,
   * not a throw, when the session is not open.
   */
  public loseStream(sessionId: string): Refusal | undefined {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      return this.#sessionNotOpen(sessionId, "lose the stream of");
    }
    entry.loseStream();
    return undefined;
  }

  /**
   * Tell a session the stream refused the position it was opened after, so its next read opens
   * the window elsewhere. Answers with a refusal, not a throw, when the session is not open.
   */
  public refuseStreamCursor(sessionId: string, cursor: EventCursor): Refusal | undefined {
    const entry = this.#entriesBySessionId.get(sessionId);
    if (entry === undefined) {
      return this.#sessionNotOpen(sessionId, "refuse a stream position of");
    }
    entry.refuseStreamCursor(cursor);
    return undefined;
  }

  /**
   * Ask for a re-read of every open session a read can help — the window-focus and reconnect
   * path. A session whose replay is under way is left to it, since a read would start the replay
   * over. A session behind for a cause its replay raises again is left until a person asks, or
   * every focus would replay its log to fail on the same row.
   */
  public requestRefreshOfEverySession(reason: RefreshReason): void {
    for (const entry of this.#entriesBySessionId.values()) {
      const { degradedCause, isReplaying } = entry.store.snapshot();
      if (isReplaying || (degradedCause !== undefined && isRaisedAgainOnReplay(degradedCause))) {
        continue;
      }
      entry.refreshScheduler.request(reason);
    }
  }

  /** How many reads a session's scheduler has performed; an assertion seam for tests. */
  public refreshCountFor(sessionId: string): number {
    return this.#entriesBySessionId.get(sessionId)?.refreshScheduler.performCount ?? 0;
  }

  /** How many drains a session's queue has performed; an assertion seam for tests. */
  public applyDrainCountFor(sessionId: string): number {
    return this.#entriesBySessionId.get(sessionId)?.applyQueue.drainCount ?? 0;
  }

  /**
   * Subscribe to opens and closes, through the shared emitter so a listener unsubscribing another
   * during delivery cannot make it miss the event, and one throwing listener does not silence
   * the rest.
   */
  public subscribe(listener: (change: SessionRegistryChange) => void): Unsubscribe {
    return this.#changes.subscribe(listener);
  }

  /**
   * Subscribe to where each session's stream opens: once its first read places the window, and
   * again whenever a read or a rejoined tail moves it. Through the shared emitter, for
   * `subscribe`'s reasons.
   */
  public subscribeToStreamOpenings(listener: (opening: SessionStreamOpening) => void): Unsubscribe {
    return this.#streamOpenings.subscribe(listener);
  }

  /**
   * Subscribe to each failed read of an open session, by session id, so a session whose stream
   * waits on its read is asked again. Through the shared emitter, for `subscribe`'s reasons.
   */
  public subscribeToReadFailures(listener: (sessionId: string) => void): Unsubscribe {
    return this.#readFailures.subscribe(listener);
  }

  /** True once `disposeAll` has run. A disposed registry opens nothing. */
  public get isDisposed(): boolean {
    return this.#disposed;
  }

  /** Close every session and drop every listener. The window is going away. */
  public disposeAll(): void {
    for (const sessionId of [...this.#entriesBySessionId.keys()]) {
      this.close(sessionId);
    }
    this.#changes.clear();
    this.#streamOpenings.clear();
    this.#readFailures.clear();
    this.#disposed = true;
  }

  /** The open entry for a session, opened now when it is not. */
  #openEntry(sessionId: string): OpenSessionEntry {
    const existing = this.#entriesBySessionId.get(sessionId);
    if (existing !== undefined) {
      return existing;
    }
    if (this.#disposed) {
      // Opening owes the caller a store, so a refusal has no return channel and travels as a throw.
      throw new RefusalError(
        refuse(
          SESSION_REGISTRY_ORIGIN,
          "registry-disposed",
          `cannot open session ${sessionId}: this window's session registry has been disposed.`,
        ),
      );
    }
    const entry = new OpenSessionEntry(sessionId, this.#options);
    // Released by `entry.dispose`, which drops every listener.
    entry.subscribeToStreamPosition((position) => {
      this.#streamOpenings.emit({ sessionId, ...position });
    });
    entry.subscribeToReadFailure(() => {
      this.#readFailures.emit(sessionId);
    });
    this.#entriesBySessionId.set(sessionId, entry);
    this.#forgetOpenSessionIds();
    this.#changes.emit({ sessionId, change: "opened" });
    return entry;
  }

  /**
   * Close a session that answered it no longer exists once no screen shows it, so nothing asks
   * the background service for it again; an entry already replaced is left alone.
   */
  #closeWhenGoneAndUnseen(sessionId: string, entry: OpenSessionEntry): void {
    if (entry.isGone && !entry.isOnScreen && this.#entriesBySessionId.get(sessionId) === entry) {
      this.close(sessionId);
    }
  }

  /** Drop the cached open set. Called from the two places that change it. */
  #forgetOpenSessionIds(): void {
    this.#openSessionIdsSnapshot = undefined;
  }

  #sessionNotOpen(sessionId: string, attempted: string): Refusal {
    return refuse(
      SESSION_REGISTRY_ORIGIN,
      "session-not-open",
      `cannot ${attempted} session ${sessionId}: it is not open in this ` +
        `window. Open it before delivering to it, or drop the delivery.`,
    );
  }
}
