// What a waiting row reads beyond its own row: where its queue item stands, the acts on it, the
// drag that moves it, and whether the service can be reached. A context, as the row toggles are,
// so the person's message card reaches them without a prop through every row. The context holds
// one channel for the feed's life, and a row reads its own share through it, so a change to the
// waiting rows renders the rows that wait and no other.

import { createContext, type Context } from "react";

import type { QueueItemNotDeliveredReason } from "@ai-sidekicks/contracts/run/queue";

import { codeWords } from "#renderer/lib/code-words.js";
import { readCompactionNotApplied } from "#renderer/lib/compaction.js";
import { NOT_DELIVERED_WORDS } from "#renderer/lib/not-delivered-words.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { ReorderDrag } from "#renderer/lib/reorder-drag.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ComposerRequests } from "#renderer/store/session/composer-requests.js";
import type { WaitingRow } from "./placement.js";
import type { QueueFeed } from "./reading.js";

/** An act a waiting row offers, by the word it is pressed by. */
export type WaitingRowAct = "Retry" | "Edit" | "Remove" | "Send now" | "Move";

/** A refused act on a waiting row: the row it was pressed on, the act, and the refusal. */
export interface WaitingRowRefusal {
  readonly rowKey: string;
  readonly act: WaitingRowAct;
  readonly refusal: ExtendedRefusal;
}

/** The feed's waiting rows, the acts on them, and whether the service can be reached. */
export interface WaitingRows {
  readonly sessionStore: SessionStore;
  /** Each waiting row by its key, in the order drawn. */
  readonly waitingRowByKey: ReadonlyMap<string, WaitingRow>;
  /** The session's queue reading, whose cancel, retry and reorder a waiting row offers. */
  readonly queue: QueueFeed;
  /** What the transcript asks of the session's composer: an edit, words back, a send now. */
  readonly composerRequests: ComposerRequests;
  /** The row whose words the draft is editing, or `undefined`. */
  readonly editingRowKey: string | undefined;
  /** Whether the lead has a turn running, which `Send now` interrupts. */
  readonly hasActiveTurn: boolean;
  /** Offline, waiting rows read `Queued` and failed rows keep their original reasons. */
  readonly isServiceUnreachable: boolean;
  /** The pointer drag that moves a waiting row within the stack. */
  readonly drag: ReorderDrag<string>;
  /** Only queued items the person can rearrange, in the drag's order. */
  readonly movableKeys: readonly string[];
  /** Moves a waiting row one place up (`-1`) or down (`1`), as ↑ and ↓ on its grip do. */
  readonly moveRow: (rowKey: string, step: -1 | 1) => void;
  /** The last refused act, under the row it was pressed on; cleared at the next press. */
  readonly refusal: WaitingRowRefusal | undefined;
  /**
   * Runs `call`, the act `act` on the row under `rowKey`, clearing the last refusal first; a
   * refusal it ends in stands under that row, reported under `origin`, unless its item has already
   * left the queue or a newer press came first.
   */
  readonly runAct: (
    rowKey: string,
    act: WaitingRowAct,
    origin: string,
    call: () => Promise<void>,
  ) => void;
  /** The last move that landed, under the row it moved, with the words that name its new place. */
  readonly lastMove: { readonly rowKey: string; readonly sentence: string } | undefined;
}

/**
 * The feed's waiting rows as its latest render holds them, read by each row for its own key. The
 * feed adopts each render's value as it renders and says it changed once that render commits.
 */
export class WaitingRowsChannel {
  readonly #changes = new Emitter<void>("waiting rows");
  #waitingRows: WaitingRows | undefined;

  /** Watch the waiting rows. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  /** The waiting rows when the row under `rowKey` is one of them, else `undefined`. */
  public waitingRowsOf = (rowKey: string): WaitingRows | undefined =>
    this.#waitingRows?.waitingRowByKey.has(rowKey) === true ? this.#waitingRows : undefined;

  /** An ended turn can only send a new turn on the connected, resting lead. */
  public retryQueue = (): QueueFeed | undefined => {
    const rows = this.#waitingRows;
    return rows?.isServiceUnreachable || rows?.hasActiveTurn ? undefined : rows?.queue;
  };

  /** The session that owns a failed send, including a row kept outside the queue. */
  public get sessionStore(): SessionStore | undefined {
    return this.#waitingRows?.sessionStore;
  }

  /** Holds `waitingRows` as the value rows read from now on, telling no watcher yet. */
  public adopt(waitingRows: WaitingRows): void {
    this.#waitingRows = waitingRows;
  }

  /** Tells every watcher the value adopted last stands, once the render that adopted it commits. */
  public publish(): void {
    this.#changes.emit();
  }
}

/** The row and its announcement must agree on whether retry could repeat a message. */
export function deliveryFailure(reason: QueueItemNotDeliveredReason | undefined):
  | { readonly heading: string; readonly mayDuplicate: true; readonly reason: string }
  | {
      readonly heading: string;
      readonly mayDuplicate: false;
      readonly reason: string | undefined;
    } {
  if (
    reason?.kind === "failed" &&
    (reason.cause === "providerRecordUnreadable" || reason.cause === "notReturned")
  ) {
    return {
      heading: "Delivery unconfirmed",
      mayDuplicate: true,
      reason: ["Retry may send a duplicate", reason.providerFailureDetail]
        .filter(Boolean)
        .join(" · "),
    };
  }
  return {
    heading: NOT_DELIVERED_WORDS,
    mayDuplicate: false,
    reason: reason === undefined ? undefined : notDeliveredReasonLine(reason),
  };
}

/** The feed's waiting rows channel; `undefined` outside a feed, where no row waits. */
export const WaitingRowsContext: Context<WaitingRowsChannel | undefined> = createContext<
  WaitingRowsChannel | undefined
>(undefined);

/** The prompt hook's refusal, including its own words when it sent any. */
export function blockedByHookLine(hookWords: string | undefined): string {
  return hookWords === undefined ? "Blocked by hook" : `Blocked by hook · ${hookWords}`;
}

/**
 * The reason line under a waiting row whose delivery failed, the same for every kind of item:
 * `Blocked by hook` with the hook's own words, where it gave any, for one the person's prompt hook
 * blocked, the cause for a compaction that did not compact where one is known, `Timed out` for a
 * message past the delivery timeout, and the provider's own words for a failed delivery where it
 * gave any.
 */
function notDeliveredReasonLine(reason: QueueItemNotDeliveredReason): string | undefined {
  switch (reason.kind) {
    case "refusedByHook":
      return blockedByHookLine(reason.words);
    case "notCompacted":
      return readCompactionNotApplied(reason.compaction).cause;
    case "timedOut":
      return codeWords(reason.kind);
    case "failed":
      return reason.providerFailureDetail;
  }
}
