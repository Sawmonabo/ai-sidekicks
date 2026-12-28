// The messages this window sent into one session, from the press until the transcript lets them
// go, and the sends that failed. A message is in the transcript from the press, under the key its
// send carries, and keeps that key once the service has it, so its row never mounts twice; a
// failed send's row leaves and one line saying why stands where it stood while the session's view
// is open. The view's close takes every such line away, and a send that fails after its view
// closed, until a view opens again, leaves none, so a reopen shows no line; a refused save of its
// words is said all the same. A send the service has reported, by its queue item
// or its logged message, waits only while the service says it waits, and is let go once no row
// reads its key. Held with the session store, so a transcript mounted again draws the sends as
// they were, and none is written anywhere.

import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { TRANSCRIPT_READ_LIMIT_MAX } from "@ai-sidekicks/contracts/transcript/limits";
import type { ProjectedSessionEvent } from "./entities/vocabulary.js";
import type { AgentQueueItemReceiptRequest } from "@ai-sidekicks/contracts/run/control";
import type { HeldSessionDraft } from "@ai-sidekicks/contracts/session/draft";
import { readWireString } from "#renderer/lib/wire/strings.js";
import type {
  AgentQueueItemCreateRequest,
  QueueItemSummary,
} from "@ai-sidekicks/contracts/run/queue";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal, RefusalFolder } from "#renderer/lib/refusal/extensions.js";
import { Emitter } from "#renderer/lib/emitter.js";

/** Where the person left the caret when a message went into the queue. */
export interface DraftCaret {
  readonly selectionStart: number;
  readonly selectionEnd: number;
  readonly selectionDirection?: HTMLTextAreaElement["selectionDirection"];
  readonly textLength: number;
}

/** A staged file or the local chip shown while it copies. */
export interface SentFile {
  readonly id: string;
  readonly name: string;
  readonly sizeBytes: number | undefined;
  readonly isCopying?: boolean;
}

/** The message cannot leave until the person retries or takes it back to edit. */
export interface FailedCopy {
  readonly reasons: readonly string[];
  readonly retry: () => void;
  readonly edit: () => void;
}

/** One message sent from this window: its words, and the item the service queued. */
export interface SentMessage {
  readonly kind: "sent";
  /** The send's own key, which its transcript row is drawn under from the press on. */
  readonly key: string;
  readonly content: string;
  readonly fileMentions?: AgentQueueItemCreateRequest["fileMentions"];
  readonly files?: readonly SentFile[];
  readonly failedCopy?: FailedCopy;
  /** Edits keep their row key but send under the new request's key. */
  readonly clientIdempotencyKey?: string;
  /** When Send was pressed, as an ISO-8601 instant. */
  readonly sentAt: string;
  /** The queue item the service answered with; absent until it answers. */
  readonly queueItemId?: string;
  /**
   * The waiting item an edit of this row replaces, whose place the row keeps until the reading
   * reads the item that replaced it.
   */
  readonly editOf?: string;
  /**
   * Whether the service has reported the message, its item read or its message in the log; from
   * then on it waits only while the queue says it waits.
   */
  readonly isReported?: true;
}

/** A send that failed: the line standing where its row stood. */
export interface FailedSend {
  readonly kind: "failed";
  /** The failed send's own key, which the line is drawn under. */
  readonly key: string;
  /** The line's words: `Send failed · <cause>`. */
  readonly label: string;
  readonly folder?: RefusalFolder;
  readonly pendingFolder?: string;
  /** When the send failed, as an ISO-8601 instant. */
  readonly failedAt: string;
  /** The newest event of the session's log when the send failed, which the line stands after. */
  readonly afterEventId: string | undefined;
}

/** What one session's store holds of this window's sends, in the order they were pressed. */
export type SentMessageEntry = SentMessage | FailedSend;

/** A lost reply follows only the draft revision restored from that press. */
export interface UnansweredSend {
  readonly rowKey: string;
  readonly request: AgentQueueItemReceiptRequest["request"];
  readonly forget: () => void;
  confirmed: boolean;
  onConfirmation?: () => void;
}

/** One session's sent messages and failed sends, published to the transcript that draws them. */
export class SentMessages {
  readonly #changes = new Emitter<void>("sent messages");
  #transcript: SentTranscript = { entries: [], handBackFailures: new Map() };
  readonly #unanswered = new Map<string, UnansweredSend>();
  /** An outstanding draft save may outlive its view, but never a retry of this key. */
  readonly #returning = new Map<string, FailedSaveLine>();
  readonly #handedBack = new Map<string, FailedSaveLine | undefined>();
  readonly #presses = new Map<string, MessagePress>();
  #hasViewClosed = false;
  #views = 0;

  /** The entries as they stand, one array between changes. */
  public snapshot = (): readonly SentMessageEntry[] => this.#transcript.entries;

  /** One subscription keeps both the sent rows and their hand-back failures current. */
  public transcript = (): SentTranscript => this.#transcript;

  /** Watch the entries. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  /** Track a possible acceptance through reconnect, even while its failure line is hidden. */
  public awaitConfirmation(
    request: UnansweredSend["request"],
    rowKey: string,
    onConfirmed?: () => void,
  ): UnansweredSend {
    const key = request.clientIdempotencyKey;
    const send: UnansweredSend = {
      rowKey,
      request,
      confirmed: false,
      forget: () => {
        if (this.#unanswered.get(key) === send) {
          this.#unanswered.delete(key);
          if (send.confirmed) onConfirmed?.();
        }
      },
    };
    this.#unanswered.set(key, send);
    return send;
  }

  /** A press still being delivered has no editable hand-back to discard. */
  public get isSending(): boolean {
    return this.snapshot().some(
      (row) =>
        row.kind === "sent" && !row.failedCopy && !row.isReported && row.queueItemId === undefined,
    );
  }

  /** Whether there is a lost reply to match against a fresh queue or transcript. */
  public get hasUnanswered(): boolean {
    return this.#unanswered.size > 0;
  }

  /** A promoted or edited row belongs to this document until its own queue receipt arrives. */
  public get hasTemporaryInput(): boolean {
    return (
      this.hasUnanswered ||
      this.snapshot().some(
        (row) => row.kind === "sent" && !row.isReported && row.queueItemId === undefined,
      )
    );
  }

  /** A late acknowledgment withdraws its failure and only that press's untouched hand-back. */
  public confirm(keys: ReadonlyMap<string, string>): void {
    for (const key of this.#returning.keys()) {
      if (keys.has(key)) this.#retire(key);
    }
    for (const [key, send] of this.#unanswered) {
      const queueItemId = keys.get(key);
      if (queueItemId !== undefined) {
        this.#identifyPress(key, queueItemId);
        send.confirmed = true;
        send.forget();
        send.onConfirmation?.();
      }
    }
    const kept = this.#transcript.entries.filter(
      (entry) => entry.kind !== "failed" || !keys.has(entry.key),
    );
    if (kept.length !== this.#transcript.entries.length) {
      this.#publish(kept);
    }
  }

  /** A message left at the press: it is drawn under `message.key` from now on. */
  public press(message: Omit<SentMessage, "kind" | "queueItemId">): void {
    this.#publish([...this.#transcript.entries, { kind: "sent", ...message }]);
  }

  /** Update files under the original key so a retry never appends another row. */
  public showFiles(key: string, files: readonly SentFile[], failedCopy?: FailedCopy): void {
    this.#publish(
      this.#transcript.entries.map((entry) => {
        if (entry.kind !== "sent" || entry.key !== key) {
          return entry;
        }
        const { failedCopy: _earlier, ...message } = entry;
        return failedCopy === undefined ? { ...message, files } : { ...message, files, failedCopy };
      }),
    );
  }

  /** Remove one failure whose cause the person fixed. */
  public dismiss(key: string): void {
    this.#retire(key);
    this.#publish(
      this.#transcript.entries.filter((entry) => entry.kind !== "failed" || entry.key !== key),
    );
  }

  /** A requested move can wait until a run ends, even after this row has scrolled away. */
  public waitForFolder(key: string, pendingFolder: string): void {
    this.#publish(
      this.#transcript.entries.map((entry) =>
        entry.kind === "failed" && entry.key === key ? { ...entry, pendingFolder } : entry,
      ),
    );
  }

  /** The service has the message pressed under `key`, as the queue item `queueItemId`. */
  public settle(key: string, queueItemId: string, requestKey?: string): void {
    this.#identifyPress(requestKey ?? key, queueItemId);
    this.#publish(
      this.#transcript.entries.map((entry) =>
        entry.kind === "sent" &&
        entry.key === key &&
        (requestKey === undefined || (entry.clientIdempotencyKey ?? entry.key) === requestKey)
          ? { ...entry, queueItemId }
          : entry,
      ),
    );
  }

  /**
   * The row under `key` sent again in new words, replacing the waiting item `editOf` in its place:
   * a row this window sent keeps its entry, and a row it did not send takes one under its key.
   * Returns what puts the row back as it was, for an edit the service refuses.
   */
  public edit(
    key: string,
    content: string,
    sentAt: string,
    editOf: string,
    clientIdempotencyKey?: string,
    fileMentions?: AgentQueueItemCreateRequest["fileMentions"],
  ): () => void {
    const restored = this.#transcript.entries.find((entry) => entry.key === key);
    const edited: SentMessage = {
      kind: "sent",
      key,
      content,
      sentAt,
      editOf,
      fileMentions,
      ...(clientIdempotencyKey === undefined ? {} : { clientIdempotencyKey }),
    };
    this.#publish(
      restored === undefined
        ? [...this.#transcript.entries, edited]
        : this.#transcript.entries.map((entry) => (entry.key === key ? edited : entry)),
    );
    return () => {
      const current = this.#transcript.entries.find((entry) => entry.key === key);
      if (current?.kind !== "sent" || current.clientIdempotencyKey !== clientIdempotencyKey) {
        return;
      }
      this.#publish(
        restored === undefined
          ? this.#transcript.entries.filter((entry) => entry.key !== key)
          : this.#transcript.entries.map((entry) => (entry.key === key ? restored : entry)),
      );
    };
  }

  /** The service has reported the messages under `keys`, by their item or their logged message. */
  public noteReported(keys: ReadonlyMap<string, string>): void {
    this.#publish(
      this.#transcript.entries.map((entry) => {
        const queueItemId = keys.get(entry.key);
        if (entry.kind === "sent" && queueItemId !== undefined) {
          this.#identifyPress(entry.clientIdempotencyKey ?? entry.key, queueItemId);
        }
        return entry.kind === "sent" && queueItemId !== undefined
          ? { ...entry, queueItemId, isReported: true }
          : entry;
      }),
    );
  }

  /** Lets the sent messages under `keys` go: no row in the store's window reads them now. */
  public release(keys: ReadonlySet<string>): void {
    this.#publish(
      this.#transcript.entries.filter((entry) => entry.kind === "failed" || !keys.has(entry.key)),
    );
  }

  /**
   * The send pressed under its key failed: its row leaves and the line stands in its place, or,
   * while the session's view is closed, its row leaves with no line.
   */
  public fail(failed: Omit<FailedSend, "kind">): void {
    this.#retire(failed.key);
    if (this.#hasViewClosed) {
      this.#publish(this.#transcript.entries.filter((entry) => entry.key !== failed.key));
      return;
    }
    const failure: FailedSend = { kind: "failed", ...failed };
    this.#publish(
      this.#transcript.entries.some((entry) => entry.key === failed.key)
        ? this.#transcript.entries.map((entry) => (entry.key === failed.key ? failure : entry))
        : [...this.#transcript.entries, failure],
    );
  }

  /**
   * A refusal of this draft save belongs on this press's line. Retiring the line hands any
   * unsaved warning to the draft, without reviving an earlier send on reopen.
   */
  public returnFailed(failed: Omit<FailedSend, "kind">): FailedSaveLine {
    const { key } = failed;
    this.fail(failed);
    const line = new FailedSaveLine((saveFailure) => {
      if (this.#returning.get(key) !== line) return;
      const label = saveFailure ? `${failed.label} · ${saveFailure}` : failed.label;
      this.#publish(
        this.#transcript.entries.map((entry) =>
          entry.kind === "failed" && entry.key === key ? { ...entry, label } : entry,
        ),
      );
    });
    if (this.#hasViewClosed) line.retire();
    else this.#returning.set(key, line);
    return line;
  }

  /** Remember local details before dispatch, since the stream can beat its reply. */
  public rememberPress(key: string, press: MessagePress): void {
    this.#presses.delete(key);
    if (press.caret === undefined && press.callFormByPick.size === 0) return;
    this.#presses.set(key, press);
    this.#trimPresses();
  }

  /** A definitive refusal never reaches the queue. Its editor has already reclaimed the picks. */
  public forgetPress(key: string): void {
    this.#presses.delete(key);
  }

  /** Every retry carries the previous item's id as its key, even if its stream beats the reply. */
  public observeItem(item: QueueItemSummary): void {
    const prior = this.#pressFor(item);
    if (!prior) return;
    const [key, press] = prior;
    // Cancellation can reach this stream before the atomic Edit reaches the draft.
    // Retain the same bounded terminal page until its matching draft consumes the press.
    const waiting = item.state === "queued" || item.state === "notDelivered";
    if (press.queueItemId === item.id && press.waiting === waiting) return;
    this.#presses.delete(key);
    this.#presses.set(key, { ...press, queueItemId: item.id, waiting });
    this.#trimPresses();
  }

  /** Editing leaves the queued copy intact until a replacement is accepted. */
  public pressFor(item: QueueItemSummary): MessagePress | undefined {
    return this.#pressFor(item)?.[1];
  }

  /** The first hand-back consumes the local edit, including a retry keyed by the prior item. */
  public takePress(item: QueueItemSummary): MessagePress | undefined {
    const prior = this.#pressFor(item);
    if (!prior) return undefined;
    this.#presses.delete(prior[0]);
    return prior[1];
  }

  /** Coalesced Edits share their skill spellings. Only the front message owns the caret. */
  public takeEditedPress({
    editedQueueItemId,
    earlierEditedQueueItemIds = [],
  }: Pick<HeldSessionDraft, "editedQueueItemId" | "earlierEditedQueueItemIds">):
    | MessagePress
    | undefined {
    const ids = new Set<string>(earlierEditedQueueItemIds);
    if (editedQueueItemId !== undefined) ids.add(editedQueueItemId);
    if (ids.size === 0) return undefined;
    const matches = new Map<string, MessagePress>();
    for (const [key, press] of this.#presses) {
      if (press.queueItemId === undefined || !ids.has(press.queueItemId)) continue;
      this.#presses.delete(key);
      matches.set(press.queueItemId, press);
    }
    if (matches.size === 0) return undefined;
    const callFormByPick = new Map<string, string>();
    for (const id of ids) {
      for (const [key, form] of matches.get(id)?.callFormByPick ?? [])
        callFormByPick.set(key, form);
    }
    return {
      callFormByPick,
      caret: editedQueueItemId === undefined ? undefined : matches.get(editedQueueItemId)?.caret,
    };
  }

  /** Admit one draft return across views. Keep the terminal page the live queue can replay. */
  public beginHandBack(id: string): FailedSaveLine | undefined {
    if (this.#handedBack.has(id)) return undefined;
    const line = new FailedSaveLine((failure) => {
      if (this.#handedBack.get(id) !== line) return;
      const failures = new Map(this.#transcript.handBackFailures);
      if (failure) failures.set(id, failure);
      else failures.delete(id);
      this.#publish(this.#transcript.entries, failures);
    });
    if (this.#hasViewClosed) line.retire();
    this.#handedBack.set(id, line);
    if (this.#handedBack.size > TRANSCRIPT_READ_LIMIT_MAX) {
      const oldest = this.#handedBack.keys().next().value;
      if (oldest !== undefined) {
        this.#handedBack.get(oldest)?.retire();
        this.#handedBack.delete(oldest);
        if (this.#transcript.handBackFailures.has(oldest)) {
          const failures = new Map(this.#transcript.handBackFailures);
          failures.delete(oldest);
          this.#publish(this.#transcript.entries, failures);
        }
      }
    }
    return line;
  }

  /** The lead or child can be shown by more than one surface. */
  public get hasOpenView(): boolean {
    return this.#views > 0;
  }

  /** A view of the session opened: a send that fails from now on leaves its line. */
  public openView(): void {
    this.#views += 1;
    this.#hasViewClosed = false;
  }

  /** The session's last view closed: every failed send's line goes, so a reopen shows none. */
  public closeView(): void {
    this.#views -= 1;
    if (this.#views > 0) return;
    this.#hasViewClosed = true;
    for (const id of this.#returning.keys()) this.#retire(id);
    // A reopened queue may replay the item. Keep its identity but retire the old view's reply.
    for (const [id, line] of this.#handedBack) {
      line?.retire();
      this.#handedBack.set(id, undefined);
    }
    if (
      this.#transcript.handBackFailures.size > 0 ||
      this.#transcript.entries.some((entry) => entry.kind === "failed")
    ) {
      this.#publish(
        this.#transcript.entries.filter((entry) => entry.kind === "sent"),
        new Map(),
      );
    }
  }

  #retire(key: string): void {
    this.#returning.get(key)?.retire();
    this.#returning.delete(key);
  }

  #pressFor(item: QueueItemSummary): [string, MessagePress] | undefined {
    for (const [key, press] of this.#presses) {
      if (press.queueItemId === item.id || (press.queueItemId ?? key) === item.clientIdempotencyKey)
        return [key, press];
    }
    return undefined;
  }

  // Keep editing details for the live queue plus one page of recently settled work.
  #trimPresses(): void {
    if (this.#presses.size <= TRANSCRIPT_READ_LIMIT_MAX) return;
    const settled = [...this.#presses].filter(([, press]) => !press.waiting);
    for (const [key] of settled.slice(0, -TRANSCRIPT_READ_LIMIT_MAX)) this.#presses.delete(key);
  }

  #identifyPress(key: string, queueItemId: string): void {
    const press = this.#presses.get(key);
    if (press && press.queueItemId === undefined) this.#presses.set(key, { ...press, queueItemId });
  }

  #publish(
    entries: readonly SentMessageEntry[],
    handBackFailures = this.#transcript.handBackFailures,
  ): void {
    this.#transcript = { entries, handBackFailures };
    this.#changes.emit();
  }
}

/** Direct sends can be confirmed by a queue item or logged message. An addressed send's
 * provisional queued event can still end in refusal. Only its serialized receipt settles it. */
export function reportedMessages(
  events: readonly ProjectedSessionEvent[],
  items: readonly QueueItemSummary[],
): ReadonlyMap<string, string> {
  const byKey = new Map<string, string>();
  for (const event of events) {
    if (event.kind !== USER_MESSAGE_EVENT_TYPE) {
      continue;
    }
    const id = readWireString(event.payload?.["queueItemId"]);
    const key = event.payload?.["clientIdempotencyKey"];
    if (id !== undefined && typeof key === "string") {
      byKey.set(key, id);
    }
  }
  for (const item of items) {
    if (item.kind === "message" && item.clientIdempotencyKey !== undefined) {
      byKey.set(item.clientIdempotencyKey, item.id);
    }
  }
  return byKey;
}

/** The queue restores durable contents. Only the originating draft knows these editing details. */
interface MessagePress {
  readonly caret: DraftCaret | undefined;
  readonly callFormByPick: ReadonlyMap<string, string>;
  readonly queueItemId?: string;
  readonly waiting?: boolean;
}

/** A draft failure follows this exact returned press only while its line still exists. */
class FailedSaveLine {
  readonly #lifetime = new AbortController();
  readonly #label: (failure: string | undefined) => void;
  public readonly failedSend = true;
  public readonly signal: AbortSignal = this.#lifetime.signal;

  public publish = (refusal: ExtendedRefusal | undefined): void => {
    if (!this.signal.aborted) this.#label(refusal && refusedActWords("save draft", refusal));
  };

  public constructor(label: (failure: string | undefined) => void) {
    this.#label = label;
  }

  public retire(): void {
    this.#lifetime.abort();
  }
}

interface SentTranscript {
  readonly entries: readonly SentMessageEntry[];
  /** A provider's hand-back already has a log row. Its failed save belongs on that row. */
  readonly handBackFailures: ReadonlyMap<string, string>;
}
