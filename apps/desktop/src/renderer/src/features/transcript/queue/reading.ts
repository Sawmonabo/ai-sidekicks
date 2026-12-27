// One session's queue reading: the feed views read, its watchers, and the refresh scheduler.
// The list, tail, cancel, retry and reorder are calls it is handed. The tail opens first and the
// snapshot is read behind it, since a list read with no stream up is stale on arrival. Rows change
// only when the daemon says so (a cancel, retry or reorder only confirms the request); canceled
// and replaced rows stay in the feed. A snapshot read that fails is retried by itself on the
// retry waits before the feed says its retries are spent.

import type { ChildHandle } from "@ai-sidekicks/contracts/agent/tree";
import type {
  AgentQueueItemCancelRequest,
  AgentQueueItemCreateRequest,
  AgentQueueItemCreateResponse,
  AgentQueueItemReorderRequest,
  QueueItemId,
  QueueItemSummary,
  RunQueueStreamFrame,
} from "@ai-sidekicks/contracts/run/queue";

import {
  NO_TRIGGERING_EVENT_KINDS,
  type ReadTriggerTarget,
} from "#renderer/store/reads/triggers.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { RefreshScheduler, type RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { keepStandingRefusal } from "#renderer/lib/reads/refresh/standing-refusal.js";
import { QueueOrder } from "./order.js";
import { drawsWaitingRow, waitingRowWordsOf } from "./item-words.js";
import { queueMessageExtras } from "#renderer/services/daemon/session/turn-input.js";
import { type Clock } from "#renderer/lib/clock.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { type ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { type WireReadPhase, type WireReadState } from "#renderer/lib/reads/wire-state.js";

/**
 * Reads one session's whole queue at one moment, in the daemon's canonical order.
 */
export type QueueListCall = (sessionId: string) => Promise<readonly QueueItemSummary[]>;

/**
 * Opens one session's live queue stream, hands each frame to `onFrame` already parsed, and
 * returns the function that closes it. Throws where the stream cannot open.
 */
export type QueueTailCall = (
  sessionId: string,
  onFrame: (frame: RunQueueStreamFrame) => void,
) => () => void;

/**
 * Sends a not-delivered item again through `agent.queueItem.create`, the request replacing it with
 * the same content, answering the item it queued. Rejects where the daemon refuses or cannot be
 * reached.
 */
export type QueueRetryCall = (
  request: AgentQueueItemCreateRequest,
) => Promise<AgentQueueItemCreateResponse>;

/**
 * Puts the waiting items in a new order through `agent.queueItem.reorder`. Rejects where the
 * daemon refuses or cannot be reached.
 */
export type QueueReorderCall = (request: AgentQueueItemReorderRequest) => Promise<void>;

/** The calls one queue reading makes. */
export interface QueueCalls {
  /** Absent on the lead. A helper has its own queue under the same session id. */
  readonly childHandle?: ChildHandle;
  readonly list: QueueListCall;
  /** A session may hold a draft that needs a newly admitted item before the stream advances. */
  readonly onItem?: (item: QueueItemSummary) => void;
  readonly tail: QueueTailCall;
  /** Cancel in one write with the requested draft return. */
  readonly cancel: (request: AgentQueueItemCancelRequest) => Promise<void>;
  readonly retry: QueueRetryCall;
  readonly reorder: QueueReorderCall;
}

/**
 * The queue as a view reads it. `phase` is `reading` until the first snapshot lands and
 * `refused` when the newest one failed, so an empty list is never mistaken for an empty queue.
 */
export interface QueueFeed extends WireReadState {
  /**
   * Where a failed snapshot read stands: still retried by itself, or its retries spent.
   * `undefined` while the newest read did not fail.
   */
  readonly readRetryStanding: RetryStanding | undefined;
  /** In queue order: each row's `position`, lowest first. */
  readonly items: readonly QueueItemSummary[];
  /** The item is busy from the first press until the action and any draft save finish. */
  readonly pendingItemIds: ReadonlySet<string>;
  /** Run a composer action only if no other action on this item has started. */
  readonly actOnItem: (queueItemId: string, action: () => Promise<void>) => Promise<void>;
  /** Edit returns the failed message to its session draft. Remove leaves the draft alone. */
  readonly cancelItem: (
    queueItemId: string,
    options?: Pick<AgentQueueItemCancelRequest, "returnToDraft">,
  ) => Promise<void>;
  /** Sends one not-delivered item again; a second ask while one is in flight does nothing. */
  readonly retryItem: (queueItemId: string) => Promise<void>;
  /**
   * Each item this reading's retries queued, to the item it sent again, so a retry that fails
   * again is told apart and its row keeps the place and key of the row it sent again.
   */
  readonly retriedItemFrom: ReadonlyMap<string, string>;
  /**
   * Puts the waiting items in `queueItemIds`' order, which names each waiting item once. Rejects
   * with the daemon's refusal; the rows move when the tail reports the new order.
   */
  readonly reorderItems: (queueItemIds: readonly string[]) => Promise<void>;
  /** Reads the queue again on a person's press, as `Try again` on a failed read asks. */
  readonly readAgain: () => void;
}

/**
 * One session's live queue reading and everyone watching it. The first watcher opens the tail
 * and takes the snapshot once; a later one is handed the reading in hand.
 */
export class SessionQueueReading implements ReadTriggerTarget {
  /**
   * Empty: the tail carries every row change, so no session event makes this list stale. Only
   * the window returning or a repaired connection does.
   */
  public readonly triggeringEventKinds: ReadonlySet<string> = NO_TRIGGERING_EVENT_KINDS;
  readonly #sessionId: string;
  readonly #calls: QueueCalls;
  readonly #refresh: RefreshScheduler;
  /** The snapshot read's own timed retries after it fails. */
  readonly #snapshotRetries: ReadRetries;
  #pendingItemIds: ReadonlySet<string> = new Set();
  readonly #order = new QueueOrder();
  /** The line every snapshot read is on: a newer one supersedes the one it replaced. */
  readonly #readLine = new ReadScope();
  readonly #listeners = new Set<() => void>();
  readonly #onIdle: () => void;
  /**
   * Whether the registry has forgotten this reading. Terminal: watching a retired reading would
   * revive it outside the registry, and the next view would mint a second one for the session.
   */
  #isRetired = false;
  #closeTail: (() => void) | undefined = undefined;
  #phase: WireReadPhase = "reading";
  #readRefusal: ExtendedRefusal | undefined = undefined;
  #items: readonly QueueItemSummary[] = EMPTY_ITEMS;
  #retriedItemFrom: ReadonlyMap<string, string> = new Map<string, string>();
  #feed: QueueFeed;
  readonly #readAgain = (): void => {
    this.requestRead("user-request");
  };

  /** The reading as it stands. One object for every watcher, stable between changes. */
  public snapshot = (): QueueFeed => this.#feed;

  readonly #reorderItems = async (queueItemIds: readonly string[]): Promise<void> => {
    const [first, ...rest] = queueItemIds.map((queueItemId) =>
      heldIdAsWireId<QueueItemId>(queueItemId),
    );
    if (first === undefined) {
      return;
    }
    await this.#calls.reorder({
      sessionId: heldIdAsWireId(this.#sessionId),
      queueItemIds: [first, ...rest],
    });
  };

  // Views can share a row. Check here before the first await, even before a disabled button
  // reaches the other view. A refusal releases the item without touching the draft.
  readonly #actOnItem: QueueFeed["actOnItem"] = async (queueItemId, action) => {
    if (this.#pendingItemIds.has(queueItemId)) {
      return;
    }
    this.#pendingItemIds = new Set(this.#pendingItemIds).add(queueItemId);
    this.#publish();
    try {
      await action();
    } finally {
      const remaining = new Set(this.#pendingItemIds);
      remaining.delete(queueItemId);
      this.#pendingItemIds = remaining;
      this.#publish();
    }
  };

  readonly #cancelItem: QueueFeed["cancelItem"] = (queueItemId, options) =>
    this.#actOnItem(queueItemId, () =>
      this.#calls.cancel({
        queueItemId: heldIdAsWireId(queueItemId),
        returnToDraft: options?.returnToDraft ?? false,
      }),
    );

  readonly #retryItem: QueueFeed["retryItem"] = (queueItemId) =>
    this.#actOnItem(queueItemId, () => this.#retry(queueItemId));

  public constructor(clock: Clock, sessionId: string, calls: QueueCalls, onIdle: () => void) {
    this.#sessionId = sessionId;
    this.#calls = calls;
    this.#onIdle = onIdle;
    this.#refresh = new RefreshScheduler({
      clock,
      perform: (reasons) => this.#readSnapshot(reasons),
    });
    this.#snapshotRetries = new ReadRetries(clock);
    this.#feed = this.#composeFeed();
  }

  /**
   * Ask for a fresh snapshot, coalesced by the scheduler so views that mount together on one
   * session cost one call. The tail keeps rows current while it is up; this covers the time it
   * was not.
   */
  public requestRead(reason: RefreshReason): void {
    if (reason === "subscribe" && this.#closeTail !== undefined) {
      // The open took the first read, so a view joining an open reading asks for nothing.
      return;
    }
    this.#refresh.request(reason);
  }

  /** Whether this reading has been retired. A retired one serves nobody again. */
  public get isRetired(): boolean {
    return this.#isRetired;
  }

  /** Watch the reading. The first watcher opens it; the last to leave closes it. */
  public watch(listener: () => void): () => void {
    if (this.#isRetired) {
      throw new Error("A retired queue reading was watched; ask the registry for a live one");
    }
    this.#openTail();
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
      if (this.#listeners.size === 0) {
        // The last view left: close the stream and forget the reading, so a later view reads
        // afresh instead of being handed a list nobody kept current.
        this.#isRetired = true;
        this.#snapshotRetries.cancel();
        this.#refresh.dispose();
        this.#readLine.abandon();
        this.#closeTail?.();
        this.#closeTail = undefined;
        this.#onIdle();
      }
    };
  }

  #openTail(): void {
    if (this.#closeTail !== undefined) {
      return;
    }
    this.#closeTail = this.#calls.tail(this.#sessionId, (frame) => {
      for (const change of frame.changes) {
        this.#order.merge(change.item);
        this.#calls.onItem?.(change.item);
      }
      this.#items = this.#order.items();
      this.#publish();
    });
    // Taken now rather than behind the scheduler's window: the tail is already up, and the
    // fold accounts for the rows it delivers before the snapshot lands.
    void this.#readSnapshot(["subscribe"]);
  }

  async #readSnapshot(reasons: readonly RefreshReason[]): Promise<void> {
    if (this.#closeTail === undefined) {
      return;
    }
    const round = this.#readLine.openRound();
    const before = this.#order.beforeSnapshot();
    let items: readonly QueueItemSummary[];
    try {
      items = await this.#calls.list(this.#sessionId);
    } catch (rejection) {
      // The rows already folded stay; only the read failed, and it is retried by itself while
      // retries are left. Its cause goes to the diagnostic capture, since the view's line names
      // none. A refusal in the same words as the standing one keeps it, so it is not said again.
      round.settle(() => {
        recordRejectedRequest(QUEUE_LIST_ORIGIN, "queue-not-read", rejection);
        this.#snapshotRetries.noteFailed(() => {
          this.#refresh.request("timed-retry");
        });
        this.#phase = "refused";
        this.#readRefusal = keepStandingRefusal(
          this.#readRefusal,
          coerceToRefusal(rejection, QUEUE_LIST_ORIGIN),
          reasons,
        );
        this.#publish();
      });
      return;
    }
    // A superseded round and an abandoned line each install nothing.
    round.settle(() => {
      this.#snapshotRetries.noteRead();
      this.#order.replaceWithSnapshot(items, before);
      this.#items = this.#order.items();
      for (const item of this.#items) {
        if (item.state === "queued" || item.state === "notDelivered") this.#calls.onItem?.(item);
      }
      this.#phase = "read";
      this.#readRefusal = undefined;
      this.#publish();
    });
  }

  // Replaces the row's item with the same content, keyed by its id, so a second press answers as
  // the first did. A message goes again in its own words; the service sends a held compaction
  // again as a compaction and reads none of its content.
  async #retry(queueItemId: string): Promise<void> {
    const item = this.#items.find((held) => held.id === queueItemId);
    if (item === undefined || !drawsWaitingRow(item)) {
      throw new Error(`Queue item ${queueItemId} could not be sent again from this queue`);
    }
    const request: AgentQueueItemCreateRequest = {
      sessionId: heldIdAsWireId(this.#sessionId),
      clientIdempotencyKey: item.id,
      content: waitingRowWordsOf(item),
      ...(item.kind === "message" ? queueMessageExtras([item]) : {}),
      replacesQueueItemId: item.id,
    };
    const queued = await this.#calls.retry(request);
    this.#retriedItemFrom = new Map([...this.#retriedItemFrom, [queued.queueItemId, item.id]]);
  }

  #composeFeed(): QueueFeed {
    return {
      pendingItemIds: this.#pendingItemIds,
      actOnItem: this.#actOnItem,
      cancelItem: this.#cancelItem,
      retryItem: this.#retryItem,
      retriedItemFrom: this.#retriedItemFrom,
      reorderItems: this.#reorderItems,
      readAgain: this.#readAgain,
      phase: this.#phase,
      readRefusal: this.#readRefusal,
      readRetryStanding: this.#snapshotRetries.standing,
      items: this.#items,
    };
  }

  #publish(): void {
    this.#feed = this.#composeFeed();
    for (const listener of this.#listeners) {
      listener();
    }
  }
}

const EMPTY_ITEMS: readonly QueueItemSummary[] = Object.freeze([]);

/** Names the queue's snapshot read in a refusal, so a failure says which read failed. */
const QUEUE_LIST_ORIGIN = "queue-list";
