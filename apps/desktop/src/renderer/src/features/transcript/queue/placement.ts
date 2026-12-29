// Where the person's messages stand in the log the transcript derives. A message waits as one of
// the transcript's last rows until the agent takes it, the agent's new rows landing above it; once
// taken it stands where the agent took it, at its admission, and the reply follows under it. A
// message sent from this window is drawn under its send's own key from the press on, so the row
// the press drew is the row that settles, and a send that failed leaves one line where its row
// stood and nothing of the message. A message the service hands back after taking it, a turn too
// long for the context window, leaves the flow the same way. Only the messages this window sent
// and the queue items its queue reading reports move; every other message stands at its place. A
// row keeps its key from its first drawing on: across the reply that ties a send to its item, the
// logged message that ties a waiting item to the log, and a retry that queues it again. A
// compaction the person asked for while a turn ran waits in the same stack as their own row,
// reading `/compact`; the log records no message for it, so once taken it leaves no row.
//
// The waiting rows are handed back apart from the log, so a log that grew only at its end reaches
// the transcript's derivation as an appended stretch, and a stretch that names no message, no
// admission and no handed-back turn is placed by appending it, with no pass over the log.

import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { AgentRunFailedPayload } from "@ai-sidekicks/contracts/run/events";
import type {
  AgentQueueItemHandedBackPayload,
  QueueItemHandBackReason,
  QueueItemSummary,
} from "@ai-sidekicks/contracts/run/queue";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";

import { formatCount } from "#renderer/lib/wire/figures.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { type ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import {
  reportedMessages,
  type FailedSend,
  type SentMessage,
  type SentMessageEntry,
} from "#renderer/store/session/sent-messages.js";
import { transcriptGrowthOf } from "../window/row-positions.js";
import { SEND_FAILED_ROW_TYPE } from "../system-messages/content.js";
import { drawsWaitingRow, isHandOffSeed, waitingRowWordsOf } from "./item-words.js";

/** A row waiting to be taken: the queue item it is, once known, as the queue reading read it. */
export interface WaitingRow {
  readonly queueItemId: string | undefined;
  /** The item as the queue reading last read it; `undefined` before it has. */
  readonly item: QueueItemSummary | undefined;
  readonly sent?: SentMessage;
}

/** What the queue reading reports that the placement reads. */
export interface PlacedQueue {
  readonly child?: Pick<ChildRunLink, "kind" | "childHandle" | "childRunId"> | undefined;
  /** A failed draft save adds to the provider hand-back already in the log. */
  readonly handBackFailures?: ReadonlyMap<string, string>;
  /** Replies lost while the transcript was away have no visible failure line to match. */
  readonly hasUnanswered?: boolean;
  /** Resolve a historical refusal against its original binding, if the log can still identify it. */
  readonly providerAt?: (
    events: readonly ProjectedSessionEvent[],
    index: number,
  ) => string | undefined;
  /** The items, in queue order. */
  readonly items: readonly QueueItemSummary[];
  /** Each item a retry queued, to the item it sent again. */
  readonly retriedItemFrom: ReadonlyMap<string, string>;
}

/** The log as the transcript derives it, the rows waiting after it, and what the sends learned. */
export interface PlacedLog {
  readonly handBackLabels: ReadonlyMap<string, string>;
  /** Accepted requests, keyed by the press even where an edit keeps its original row key. */
  readonly confirmed: ReadonlyMap<string, string>;
  /** The log with each message where it stands; no waiting row is among them. */
  readonly events: readonly ProjectedSessionEvent[];
  /** The waiting rows, in the order drawn, after every event of `events`. */
  readonly waitingEvents: readonly ProjectedSessionEvent[];
  /** Each waiting row by its key, in the order drawn. */
  readonly waitingRowByKey: ReadonlyMap<string, WaitingRow>;
  /** The key each log event drawn under a send's key is drawn under, by the event's id. */
  readonly rowKeyByEventId: ReadonlyMap<string, string>;
  /** The sends the service has now reported, by their item or their logged message. */
  readonly reportedKeys: ReadonlyMap<string, string>;
  /** The keys of sent messages no row reads any longer. */
  readonly releasableKeys: ReadonlySet<string>;
}

/**
 * Places one session's messages over its log, holding the events it made so each keeps its
 * identity from one pass to the next and the derivation reads it as the row it already drew.
 */
export class SentMessagePlacement {
  readonly #sessionId: string;
  /** The log's own events this window drew under another key or kind, each copied once. */
  readonly #copies = new WeakMap<ProjectedSessionEvent, ProjectedSessionEvent>();
  /** The events made for rows the log holds no event for, by key, kept while their row stands. */
  #madeEvents = new Map<string, ProjectedSessionEvent>();
  /** The last pass: what it was handed and what it answered, which an appended stretch extends. */
  #last: PlacementPass | undefined;

  /** `sessionId` is the session whose log this places, which every row made here carries. */
  public constructor(sessionId: string) {
    this.#sessionId = sessionId;
  }

  /**
   * The log `events` with the messages placed. `entries` are this window's sends, `queue` what the
   * queue reading reports, and `isTailLive` whether the store's window reaches the log's end, the
   * one place waiting rows stand.
   */
  public place(
    events: readonly ProjectedSessionEvent[],
    entries: readonly SentMessageEntry[],
    queue: PlacedQueue,
    isTailLive: boolean,
  ): PlacedLog {
    const { items, retriedItemFrom } = queue;
    const last = this.#last;
    if (
      last !== undefined &&
      last.entries === entries &&
      last.hasUnanswered === queue.hasUnanswered &&
      last.handBackFailures === queue.handBackFailures &&
      last.providerAt === queue.providerAt &&
      last.child === queue.child &&
      last.items === items &&
      last.retriedItemFrom === retriedItemFrom &&
      last.isTailLive === isTailLive
    ) {
      const growth = transcriptGrowthOf(last.events, events, queue.child?.childRunId);
      let placed: PlacedLog | undefined;
      if (growth?.kind === "continuation") {
        const held = last.placed.events;
        if (held === last.events) {
          placed = { ...last.placed, events };
        } else {
          // Earlier waiting messages can shift the row. Verify its position from either
          // edge by identity, leaving a more involved rearrangement to the full pass.
          const previous = last.events[growth.position]!;
          const index =
            held[growth.position] === previous
              ? growth.position
              : held.length - events.length + growth.position;
          if (held[index] === previous)
            placed = { ...last.placed, events: held.with(index, events[growth.position]!) };
        }
      } else if (growth?.kind === "append" && !growth.events.some(movesAMessage)) {
        const stretch = growth.events;
        placed =
          stretch.length === 0
            ? last.placed
            : {
                ...last.placed,
                events:
                  last.placed.events === last.events ? events : [...last.placed.events, ...stretch],
                reportedKeys: NO_ROW_KEYS,
                releasableKeys: NO_KEYS,
              };
      }
      if (placed !== undefined) {
        this.#last = { ...last, events, placed };
        return placed;
      }
    }
    const placed = this.#placeWhole(events, entries, queue, isTailLive);
    this.#last = {
      events,
      entries,
      items,
      retriedItemFrom,
      isTailLive,
      placed,
      hasUnanswered: queue.hasUnanswered,
      handBackFailures: queue.handBackFailures,
      providerAt: queue.providerAt,
      child: queue.child,
    };
    return placed;
  }

  #placeWhole(
    events: readonly ProjectedSessionEvent[],
    entries: readonly SentMessageEntry[],
    queue: PlacedQueue,
    isTailLive: boolean,
  ): PlacedLog {
    const { items, retriedItemFrom } = queue;
    const removed = new Set<string>();
    const handedBack = handedBackLinesOf(events, queue, removed, this.#sessionId, isTailLive);
    for (const event of events) {
      if (removesMessage(event)) {
        const id = readWireString(event.payload?.["queueItemId"]);
        if (id !== undefined) {
          removed.add(id);
        }
      }
    }
    if (
      !queue.hasUnanswered &&
      entries.length === 0 &&
      items.length === 0 &&
      handedBack.size === 0 &&
      removed.size === 0
    ) {
      this.#madeEvents = new Map();
      return nothingPlacedIn(events);
    }
    const itemById = new Map(items.map((item) => [item.id as string, item]));
    const retries = retryChainsOf(retriedItemFrom);
    const reports =
      queue.hasUnanswered === true ||
      entries.some((entry) => entry.kind === "failed" || entry.queueItemId === undefined)
        ? reportedMessages(events, items)
        : NO_ROW_KEYS;
    const sends = tieUnansweredSends(entries, reports).map((send) => {
      const queueItemId =
        send.queueItemId === undefined ? undefined : retries.newest(send.queueItemId);
      return queueItemId === undefined || queueItemId === send.queueItemId
        ? send
        : { ...send, queueItemId };
    });
    const sendKeyByItemId = new Map<string, string>();
    for (const send of sends) {
      if (send.queueItemId !== undefined) {
        sendKeyByItemId.set(send.queueItemId, send.key);
      }
    }
    const isKnown = (queueItemId: string): boolean =>
      sendKeyByItemId.has(queueItemId) ||
      itemById.has(queueItemId) ||
      handedBack.has(queueItemId) ||
      removed.has(queueItemId);
    const admittedItemIds = new Set<string>();
    for (const event of events) {
      const queueItemId = queueItemIdOf(event, ADMITTED_EVENT_TYPE);
      if (queueItemId !== undefined && isKnown(queueItemId)) {
        admittedItemIds.add(queueItemId);
      }
    }
    const madeEvents = new Map<string, ProjectedSessionEvent>();
    const eventById = new Map(events.map((event) => [event.id, event]));
    const failedAfter = new Map<string | undefined, ProjectedSessionEvent[]>();
    for (const entry of entries) {
      if (entry.kind === "failed" && !reports.has(entry.key)) {
        const anchor =
          entry.afterEventId === undefined ? events[0] : eventById.get(entry.afterEventId);
        const line = this.#madeEvent(
          madeEvents,
          entry.key,
          failedLineEvent(this.#sessionId, entry, anchor),
        );
        failedAfter.set(entry.afterEventId, [...(failedAfter.get(entry.afterEventId) ?? []), line]);
      }
    }

    const placed: ProjectedSessionEvent[] = [...(failedAfter.get(undefined) ?? [])];
    const rowKeyByEventId = new Map<string, string>();
    const takenAt = new Map<string, ProjectedSessionEvent>();
    const waitingByItemId = new Map<string, ProjectedSessionEvent>();
    const loggedItemIds = new Set<string>();
    const drawnFromLogItemIds = new Set<string>();
    const handedBackDrawn = new Set<string>();
    for (const event of events) {
      const sentItemId = queueItemIdOf(event, USER_MESSAGE_EVENT_TYPE);
      const admittedItemId = queueItemIdOf(event, ADMITTED_EVENT_TYPE);
      const handedBackItemId = handedBackItemIdOf(event);
      if (sentItemId !== undefined && isKnown(sentItemId)) {
        loggedItemIds.add(sentItemId);
        // A send of this window's under its key; another window's item under the key its waiting
        // row was drawn under, while the reading reads the item.
        const sendKey =
          sendKeyByItemId.get(sentItemId) ??
          (itemById.has(sentItemId) ? retries.first(sentItemId) : undefined);
        const message = this.#copied(event, sendKey);
        const state = itemById.get(sentItemId)?.state;
        const line = handedBack.get(sentItemId);
        if (line !== undefined) {
          if (message.runStamp?.superseded !== undefined && line.isContextLimit) {
            // The rollback can arrive after the hand-back. Keep the message behind its line.
            placed.push(this.#copied(line.event, undefined, line, message.runStamp), message);
          } else {
            placed.push(this.#copied(line.event, undefined, line));
          }
          handedBackDrawn.add(sentItemId);
        } else if (
          !removed.has(sentItemId) &&
          state !== "canceled" &&
          state !== "superseded" &&
          state !== "handedBack"
        ) {
          if (sendKey !== undefined) {
            rowKeyByEventId.set(event.id, sendKey);
          }
          drawnFromLogItemIds.add(sentItemId);
          if (state === "queued" || state === "notDelivered") {
            waitingByItemId.set(sentItemId, message);
          } else if (admittedItemIds.has(sentItemId)) {
            takenAt.set(sentItemId, message);
          } else if (state === undefined && sendKeyByItemId.has(sentItemId)) {
            // Sent from here and not taken yet, though the reading has not read it.
            waitingByItemId.set(sentItemId, message);
          } else {
            placed.push(message);
          }
        }
      } else if (handedBackItemId !== undefined) {
        const line = handedBack.get(handedBackItemId);
        // A message the window no longer holds leaves its line where the turn ended.
        if (line !== undefined && !handedBackDrawn.has(handedBackItemId)) {
          placed.push(this.#copied(line.event, undefined, line));
          handedBackDrawn.add(handedBackItemId);
        }
      } else {
        const taken = admittedItemId === undefined ? undefined : takenAt.get(admittedItemId);
        if (taken !== undefined) {
          placed.push(taken);
        }
        placed.push(event);
      }
      const lines = failedAfter.get(event.id);
      if (lines !== undefined) {
        placed.push(...lines);
      }
    }

    // A queue return can precede the log or be rejected before any message was admitted.
    for (const [id, line] of handedBack) {
      if (!handedBackDrawn.has(id)) {
        placed.push(this.#madeEvent(madeEvents, line.event.id, line.event));
      }
    }
    const reportedKeys = new Map<string, string>();
    const releasableKeys = new Set<string>();
    const tail: WaitingTailRow[] = [];
    const sentItemIds = new Set<string>();
    sends.forEach((send, pressOrder) => {
      const queueItemId = send.queueItemId;
      if (send.editOf !== undefined) {
        // The edited item's own row is this one until the item that replaced it is read.
        sentItemIds.add(send.editOf);
      }
      if (queueItemId !== undefined) {
        sentItemIds.add(queueItemId);
        const isReportedNow =
          removed.has(queueItemId) || itemById.has(queueItemId) || loggedItemIds.has(queueItemId);
        if (isReportedNow && send.isReported !== true) {
          reportedKeys.set(send.key, queueItemId);
        }
        const isWaiting = isSendWaiting({
          state: removed.has(queueItemId) ? "canceled" : itemById.get(queueItemId)?.state,
          isHandedBack: handedBack.has(queueItemId),
          isTaken: admittedItemIds.has(queueItemId),
          isLogged: loggedItemIds.has(queueItemId),
          isReported: isReportedNow || send.isReported === true,
        });
        // A send no row draws, which the service has reported, is let go.
        if (
          !isWaiting &&
          !drawnFromLogItemIds.has(queueItemId) &&
          (isReportedNow || send.isReported === true)
        ) {
          releasableKeys.add(send.key);
        }
        if (!isWaiting) {
          return;
        }
      }
      if (!isTailLive) {
        return;
      }
      const item = queueItemId === undefined ? undefined : itemById.get(queueItemId);
      const event =
        (queueItemId === undefined ? undefined : waitingByItemId.get(queueItemId)) ??
        this.#madeEvent(
          madeEvents,
          send.key,
          waitingMessageEvent(
            this.#sessionId,
            send.key,
            send.content,
            send.sentAt,
            send.fileMentions,
          ),
        );
      const edited = send.editOf === undefined ? undefined : itemById.get(send.editOf);
      tail.push({
        event,
        position: (item ?? edited)?.position,
        pressOrder,
        waitingRow: { queueItemId, item, ...(send.files === undefined ? {} : { sent: send }) },
      });
    });
    if (isTailLive) {
      for (const item of items) {
        if (removed.has(item.id) || sentItemIds.has(item.id) || !drawsWaitingRow(item)) {
          continue;
        }
        if (item.state !== "queued" && item.state !== "notDelivered") {
          continue;
        }
        const rowKey = retries.first(item.id);
        // The accepted plan has its own system row. The build label appears only as a waiting
        // row, so a failed delivery can be retried without a second permanent message.
        const logged =
          item.kind === "planMessage" && !isHandOffSeed(item)
            ? undefined
            : waitingByItemId.get(item.id);
        const event =
          logged ??
          this.#madeEvent(
            madeEvents,
            rowKey,
            waitingMessageEvent(
              this.#sessionId,
              rowKey,
              waitingRowWordsOf(item),
              item.createdAt,
              item.kind === "message" ? item.fileMentions : undefined,
            ),
          );
        tail.push({
          event,
          position: item.position,
          pressOrder: 0,
          waitingRow: { queueItemId: item.id, item },
        });
      }
    }
    tail.sort(compareWaitingTailRows);
    const previousRowByKey = this.#last?.placed.waitingRowByKey;
    const waitingRowByKey = new Map<string, WaitingRow>();
    for (const waiting of tail) {
      const key = waiting.event.id;
      const held = previousRowByKey?.get(key);
      waitingRowByKey.set(
        key,
        held !== undefined &&
          held.queueItemId === waiting.waitingRow.queueItemId &&
          held.item === waiting.waitingRow.item &&
          held.sent === waiting.waitingRow.sent
          ? held
          : waiting.waitingRow,
      );
    }
    this.#madeEvents = madeEvents;
    const waitingEvents = tail.map((waiting) => waiting.event);
    const last = this.#last?.placed;
    return {
      events: placed,
      handBackLabels:
        handedBack.size === 0
          ? NO_ROW_KEYS
          : new Map([...handedBack].map(([id, line]) => [id, line.label])),
      waitingEvents:
        last !== undefined && sameObjects(last.waitingEvents, waitingEvents)
          ? last.waitingEvents
          : waitingEvents,
      waitingRowByKey:
        last !== undefined && sameEntries(last.waitingRowByKey, waitingRowByKey)
          ? last.waitingRowByKey
          : waitingRowByKey,
      rowKeyByEventId:
        last !== undefined && sameEntries(last.rowKeyByEventId, rowKeyByEventId)
          ? last.rowKeyByEventId
          : rowKeyByEventId,
      confirmed: reports.size === 0 ? NO_ROW_KEYS : reports,
      reportedKeys: reportedKeys.size === 0 ? NO_ROW_KEYS : reportedKeys,
      releasableKeys: releasableKeys.size === 0 ? NO_KEYS : releasableKeys,
    };
  }

  /**
   * `event` under `key`, or drawn as a failed send's line, the same copy on every
   * pass; `event` itself when neither is asked.
   */
  #copied(
    event: ProjectedSessionEvent,
    key: string | undefined,
    line?: HandedBackLine,
    runStamp = event.runStamp,
  ): ProjectedSessionEvent {
    if (key === undefined && line === undefined) {
      return event;
    }
    const held = this.#copies.get(event);
    if (
      held !== undefined &&
      held.id === (key ?? event.id) &&
      held.runStamp === runStamp &&
      (line === undefined || line.label === held.payload?.["label"])
    ) {
      return held;
    }
    const copy =
      line === undefined
        ? { ...event, id: key ?? event.id }
        : {
            ...event,
            ...(runStamp === undefined ? {} : { runStamp }),
            kind: SEND_FAILED_ROW_TYPE,
            payload: { label: line.label, isContextLimit: line.isContextLimit },
          };
    this.#copies.set(event, copy);
    return copy;
  }

  /**
   * The event made under `made.id` on the last pass while it still says what `made` says, else
   * `made`, kept for this pass: a waiting row and the failed line under one key are two events.
   */
  #madeEvent(
    madeEvents: Map<string, ProjectedSessionEvent>,
    key: string,
    made: ProjectedSessionEvent,
  ): ProjectedSessionEvent {
    const held = this.#madeEvents.get(key);
    const event = held !== undefined && saysTheSame(held, made) ? held : made;
    madeEvents.set(key, event);
    return event;
  }
}

/** The item a failed run hands back as too long for the context window, or `undefined`. */
function handedBackItemIdOf(event: ProjectedSessionEvent): string | undefined {
  if (event.kind === HANDED_BACK_EVENT_TYPE) {
    return queueItemIdOf(event, HANDED_BACK_EVENT_TYPE);
  }
  if (event.kind !== RUN_FAILED_EVENT_TYPE) {
    return undefined;
  }
  // The event's payload, read as the type the service checked it as when it stored it.
  const cause = (event.payload as Partial<AgentRunFailedPayload> | undefined)?.failureCause;
  return cause?.cause === "contextWindowExceeded" ? cause.returnedMessageId : undefined;
}

/** What one pass was handed, and what it answered. */
interface PlacementPass {
  readonly child: PlacedQueue["child"];
  readonly handBackFailures: PlacedQueue["handBackFailures"];
  readonly hasUnanswered: boolean | undefined;
  readonly providerAt: PlacedQueue["providerAt"];
  readonly events: readonly ProjectedSessionEvent[];
  readonly entries: readonly SentMessageEntry[];
  readonly items: readonly QueueItemSummary[];
  readonly retriedItemFrom: ReadonlyMap<string, string>;
  readonly isTailLive: boolean;
  readonly placed: PlacedLog;
}

/** What a send's item and logged message say of it this pass. */
interface SendStanding {
  readonly state: QueueItemSummary["state"] | undefined;
  readonly isHandedBack: boolean;
  /** The agent's admission of it is in the log. */
  readonly isTaken: boolean;
  /** Its message is in the store's window of the log. */
  readonly isLogged: boolean;
  /** The service reported it, this pass or before. */
  readonly isReported: boolean;
}

/**
 * Whether a send the service answered draws as a waiting row: while its item waits or was not
 * delivered, and, before the reading reads its item, while its message is logged and not taken or
 * the service has reported nothing of it yet. A send reported and then read in no waiting state,
 * or gone from both the reading and the window, never waits again.
 */
function isSendWaiting(standing: SendStanding): boolean {
  if (standing.isHandedBack) {
    return false;
  }
  if (standing.state !== undefined) {
    return standing.state === "queued" || standing.state === "notDelivered";
  }
  if (standing.isTaken) {
    return false;
  }
  return standing.isLogged || !standing.isReported;
}

/** Where a retried item's chain of retries starts and where it now ends. */
interface RetryChains {
  /** The item the first send of `queueItemId`'s words queued: its row's key. */
  readonly first: (queueItemId: string) => string;
  /** The item the newest retry of `queueItemId` queued, or `queueItemId` when none did. */
  readonly newest: (queueItemId: string) => string;
}

/** Each retry's chain, read off what each retried item sent again. */
function retryChainsOf(retriedItemFrom: ReadonlyMap<string, string>): RetryChains {
  const retriedTo = new Map<string, string>();
  for (const [retried, from] of retriedItemFrom) {
    retriedTo.set(from, retried);
  }
  const walk = (queueItemId: string, step: ReadonlyMap<string, string>): string => {
    let reached = queueItemId;
    for (let next = step.get(reached); next !== undefined; next = step.get(reached)) {
      reached = next;
    }
    return reached;
  };
  return {
    first: (queueItemId) => walk(queueItemId, retriedItemFrom),
    newest: (queueItemId) => walk(queueItemId, retriedTo),
  };
}

/** Whether an appended event moves a message: one, its admission, or a turn handed back. */
function movesAMessage(event: ProjectedSessionEvent): boolean {
  return (
    event.kind === USER_MESSAGE_EVENT_TYPE ||
    event.kind === ADMITTED_EVENT_TYPE ||
    removesMessage(event) ||
    handedBackItemIdOf(event) !== undefined
  );
}

/** The event that handed a message back, and the words its line reads. */
interface HandedBackLine {
  readonly isContextLimit: boolean;
  readonly event: ProjectedSessionEvent;
  readonly label: string;
}

/** Each message the service handed back, by its item, with the event that handed it back. */
function handedBackLinesOf(
  events: readonly ProjectedSessionEvent[],
  queue: PlacedQueue,
  removed: Set<string>,
  sessionId: string,
  isTailLive: boolean,
): Map<string, HandedBackLine> {
  const lines = new Map<string, HandedBackLine>();
  const live = new Map<string, QueueItemSummary>();
  for (const item of queue.items) {
    if (item.kind === "message" && item.state === "handedBack") live.set(item.id, item);
  }
  for (const [index, event] of events.entries()) {
    const queueItemId = handedBackItemIdOf(event);
    if (queueItemId !== undefined) {
      if (removed.has(queueItemId)) continue;
      if (event.kind !== HANDED_BACK_EVENT_TYPE && lines.has(queueItemId)) continue;
      const payload =
        event.kind === HANDED_BACK_EVENT_TYPE
          ? (event.payload as Partial<AgentQueueItemHandedBackPayload> | undefined)
          : undefined;
      const reason = payload?.handedBackReason;
      // A helper's carrier may be the lead, but the returned words belong to its own queue.
      // Only a folded turn survives a reopen. A single-message failure needs its live return.
      if (
        (payload && payload.childHandle !== queue.child?.childHandle) ||
        (queue.child?.kind === "run" &&
          payload?.runId &&
          payload.runId !== queue.child.childRunId) ||
        (reason?.kind === "messageTooLarge" && !live.has(queueItemId))
      ) {
        lines.delete(queueItemId);
        removed.add(queueItemId);
        continue;
      }
      lines.set(queueItemId, {
        event,
        isContextLimit: reason?.kind !== "messageTooLarge",
        label: handBackLabel(
          reason,
          reason?.kind === "messageTooLarge" ? queue.providerAt?.(events, index) : undefined,
          queue.handBackFailures?.get(queueItemId),
        ),
      });
    }
  }
  if (isTailLive) {
    for (const [id, item] of live) {
      if (lines.has(id) || removed.has(id) || item.state !== "handedBack") continue;
      const reason = item.handedBackReason;
      // The queue follows a handle across runs. Only the matching event proves which
      // run's provider declined this press.
      const label = handBackLabel(reason, undefined, queue.handBackFailures?.get(id));
      const anchor = events.at(-1);
      const isContextLimit = reason.kind !== "messageTooLarge";
      lines.set(id, {
        label,
        isContextLimit,
        event: {
          id: `handed-back:${id}`,
          sessionId,
          sequence: anchor?.sequence ?? 0,
          cursor: anchor?.cursor ?? "",
          occurredAt: item.updatedAt,
          kind: SEND_FAILED_ROW_TYPE,
          payload: { label, isContextLimit },
        },
      });
    }
  }
  return lines;
}

/**
 * One row of the waiting stack before it is ordered: the queue's position where the reading read
 * the item, and the press's order for a send the reading has not.
 */
interface WaitingTailRow {
  readonly event: ProjectedSessionEvent;
  readonly position: number | undefined;
  readonly pressOrder: number;
  readonly waitingRow: WaitingRow;
}

function removesMessage(event: ProjectedSessionEvent): boolean {
  return event.kind === "agent.queueItem.canceled" || event.kind === "agent.queueItem.superseded";
}

// Identical words, including two file-only messages, are distinct presses.
function tieUnansweredSends(
  entries: readonly SentMessageEntry[],
  byKey: ReadonlyMap<string, string>,
): readonly SentMessage[] {
  const sends = entries.filter((entry): entry is SentMessage => entry.kind === "sent");
  return sends.map((send) => {
    const queueItemId = byKey.get(send.clientIdempotencyKey ?? send.key);
    return send.queueItemId !== undefined || queueItemId === undefined
      ? send
      : { ...send, queueItemId };
  });
}

// The queue's order first; a send the reading has not read follows every item it has, in the
// order Send was pressed.
function compareWaitingTailRows(first: WaitingTailRow, second: WaitingTailRow): number {
  if (first.position !== undefined && second.position !== undefined) {
    return first.position - second.position;
  }
  if (first.position !== undefined || second.position !== undefined) {
    return first.position === undefined ? 1 : -1;
  }
  return first.pressOrder - second.pressOrder;
}

/** Whether two made events say the same: one kind, one time, one place and one payload. */
function saysTheSame(held: ProjectedSessionEvent, made: ProjectedSessionEvent): boolean {
  return (
    held.kind === made.kind &&
    held.occurredAt === made.occurredAt &&
    held.sequence === made.sequence &&
    held.cursor === made.cursor &&
    held.payload?.["message"] === made.payload?.["message"] &&
    held.payload?.["fileMentions"] === made.payload?.["fileMentions"] &&
    held.payload?.["label"] === made.payload?.["label"] &&
    held.payload?.["folder"] === made.payload?.["folder"]
  );
}

/** Whether two lists hold the same objects in the same order. */
function sameObjects<TItem>(left: readonly TItem[], right: readonly TItem[]): boolean {
  return left.length === right.length && left.every((item, index) => item === right[index]);
}

/** Whether two maps hold the same values under the same keys, in the same order. */
function sameEntries<TValue>(
  left: ReadonlyMap<string, TValue>,
  right: ReadonlyMap<string, TValue>,
): boolean {
  if (left.size !== right.size) {
    return false;
  }
  const rightEntries = [...right];
  return [...left].every(([key, value], index) => {
    const entry = rightEntries[index];
    return entry !== undefined && entry[0] === key && entry[1] === value;
  });
}

/** The log as handed, with nothing placed in it and nothing waiting after it. */
function nothingPlacedIn(events: readonly ProjectedSessionEvent[]): PlacedLog {
  return {
    events,
    waitingEvents: NO_EVENTS,
    waitingRowByKey: NO_WAITING_ROWS,
    rowKeyByEventId: NO_ROW_KEYS,
    confirmed: NO_ROW_KEYS,
    handBackLabels: NO_ROW_KEYS,
    reportedKeys: NO_ROW_KEYS,
    releasableKeys: NO_KEYS,
  };
}

/** The line a message the service hands back leaves where it stood. */
const HANDED_BACK_EVENT_TYPE = "agent.queueItem.handedBack" satisfies SessionEventType;
/** The provider's own limit belongs to a single-message refusal only. */
function handBackLabel(
  reason: QueueItemHandBackReason | undefined,
  provider: string | undefined,
  saveFailure?: string,
): string {
  const name = provider === undefined ? "" : ` ${provider}`;
  const label =
    reason?.kind === "messageTooLarge"
      ? `Send failed · Too long for one${name} message · ${formatCount(reason.length.limit)} characters at most`
      : reason?.kind === "cutWithEarlierTooLongTurn"
        ? "Send failed · An earlier turn was too long for this session's context window"
        : "Send failed · Too long for this session's context window";
  return saveFailure === undefined ? label : `${label} · ${saveFailure}`;
}

/**
 * Where a waiting row stands in the log's order: after every event, so a reader that orders rows
 * by their place in the log finds the waiting rows last.
 */
const WAITING_ROW_SEQUENCE = Number.MAX_SAFE_INTEGER;

/** The cursor of a waiting row the log holds no event for yet, read at no place in the log. */
export const WAITING_ROW_CURSOR = "";

/** No event waits. */
const NO_EVENTS: readonly ProjectedSessionEvent[] = [];

/** No row waits. */
const NO_WAITING_ROWS: ReadonlyMap<string, WaitingRow> = new Map();

/** No log event is drawn under another key. */
const NO_ROW_KEYS: ReadonlyMap<string, string> = new Map();

/** No sent message is named. */
const NO_KEYS: ReadonlySet<string> = new Set();

/** The event the log records when the agent takes a queued message. */
const ADMITTED_EVENT_TYPE = "agent.queueItem.admitted" satisfies SessionEventType;

/** The event the log records when a run fails, which names a message it hands back. */
const RUN_FAILED_EVENT_TYPE = "agent.run.failed" satisfies SessionEventType;

/** The queue item an event of `kind` names, or `undefined` for an event of another kind. */
function queueItemIdOf(event: ProjectedSessionEvent, kind: string): string | undefined {
  return event.kind === kind ? readWireString(event.payload?.["queueItemId"]) : undefined;
}

/** A message event for a row the log holds no event for yet: its words and when it was sent. */
function waitingMessageEvent(
  sessionId: string,
  key: string,
  content: string,
  sentAt: string,
  fileMentions: SentMessage["fileMentions"],
): ProjectedSessionEvent {
  return {
    id: key,
    sessionId,
    sequence: WAITING_ROW_SEQUENCE,
    cursor: WAITING_ROW_CURSOR,
    kind: USER_MESSAGE_EVENT_TYPE,
    occurredAt: sentAt,
    payload: { message: content, ...(fileMentions === undefined ? {} : { fileMentions }) },
  };
}

/**
 * The line a failed send leaves, under the send's key, at the place of `anchor`, the event it
 * stands after, or the log's first event, which it stands before, where it stands first.
 */
function failedLineEvent(
  sessionId: string,
  failed: FailedSend,
  anchor: ProjectedSessionEvent | undefined,
): ProjectedSessionEvent {
  return {
    id: failed.key,
    sessionId,
    sequence: anchor?.sequence ?? 0,
    cursor: anchor?.cursor ?? "",
    kind: SEND_FAILED_ROW_TYPE,
    occurredAt: failed.failedAt,
    payload: {
      label: failed.label,
      ...(failed.folder === undefined ? {} : { folder: failed.folder }),
    },
  };
}
