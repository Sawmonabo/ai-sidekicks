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
import type { ProjectedSessionEvent } from "./entities/vocabulary.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import type {
  AgentQueueItemCreateRequest,
  QueueItemSummary,
} from "@ai-sidekicks/contracts/run/queue";
import type { RefusalFolder } from "#renderer/lib/refusal/extensions.js";
import { Emitter } from "#renderer/lib/emitter.js";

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
  readonly request: AgentQueueItemCreateRequest;
  readonly forget: () => void;
  confirmed: boolean;
  onConfirmation?: () => void;
}

/** One session's sent messages and failed sends, published to the transcript that draws them. */
export class SentMessages {
  readonly #changes = new Emitter<void>("sent messages");
  #entries: readonly SentMessageEntry[] = [];
  readonly #unanswered = new Map<string, UnansweredSend>();
  /** An outstanding draft save may outlive its view, but never a retry of this key. */
  readonly #returning = new Map<string, { line: FailedSend }>();
  #hasViewClosed = false;

  /** The entries as they stand, one array between changes. */
  public snapshot = (): readonly SentMessageEntry[] => this.#entries;

  /** Watch the entries. */
  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  /** Track a possible acceptance through reconnect, even while its failure line is hidden. */
  public awaitConfirmation(request: AgentQueueItemCreateRequest, rowKey: string): UnansweredSend {
    const key = request.clientIdempotencyKey;
    const send: UnansweredSend = {
      rowKey,
      request,
      confirmed: false,
      forget: () => {
        if (this.#unanswered.get(key) === send) {
          this.#unanswered.delete(key);
        }
      },
    };
    this.#unanswered.set(key, send);
    return send;
  }

  /** Whether there is a lost reply to match against a fresh queue or transcript. */
  public get hasUnanswered(): boolean {
    return this.#unanswered.size > 0;
  }

  /** A late acknowledgment withdraws its failure and only that press's untouched hand-back. */
  public confirm(keys: ReadonlyMap<string, string>): void {
    for (const key of this.#returning.keys()) {
      if (keys.has(key)) this.#returning.delete(key);
    }
    for (const [key, send] of this.#unanswered) {
      if (keys.has(key)) {
        send.confirmed = true;
        send.forget();
        send.onConfirmation?.();
      }
    }
    const kept = this.#entries.filter((entry) => entry.kind !== "failed" || !keys.has(entry.key));
    if (kept.length !== this.#entries.length) {
      this.#publish(kept);
    }
  }

  /** A message left at the press: it is drawn under `message.key` from now on. */
  public press(message: Omit<SentMessage, "kind" | "queueItemId">): void {
    this.#publish([...this.#entries, { kind: "sent", ...message }]);
  }

  /** Update files under the original key so a retry never appends another row. */
  public showFiles(key: string, files: readonly SentFile[], failedCopy?: FailedCopy): void {
    this.#publish(
      this.#entries.map((entry) => {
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
    this.#returning.delete(key);
    this.#publish(this.#entries.filter((entry) => entry.kind !== "failed" || entry.key !== key));
  }

  /** A requested move can wait until a run ends, even after this row has scrolled away. */
  public waitForFolder(key: string, pendingFolder: string): void {
    const returning = this.#returning.get(key);
    if (returning) returning.line = { ...returning.line, pendingFolder };
    this.#publish(
      this.#entries.map((entry) =>
        entry.kind === "failed" && entry.key === key ? { ...entry, pendingFolder } : entry,
      ),
    );
  }

  /** The service has the message pressed under `key`, as the queue item `queueItemId`. */
  public settle(key: string, queueItemId: string, requestKey?: string): void {
    this.#publish(
      this.#entries.map((entry) =>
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
  ): () => void {
    const restored = this.#entries.find((entry) => entry.key === key);
    const edited: SentMessage = {
      kind: "sent",
      key,
      content,
      sentAt,
      editOf,
      ...(clientIdempotencyKey === undefined ? {} : { clientIdempotencyKey }),
    };
    this.#publish(
      restored === undefined
        ? [...this.#entries, edited]
        : this.#entries.map((entry) => (entry.key === key ? edited : entry)),
    );
    return () => {
      const current = this.#entries.find((entry) => entry.key === key);
      if (current?.kind !== "sent" || current.clientIdempotencyKey !== clientIdempotencyKey) {
        return;
      }
      this.#publish(
        restored === undefined
          ? this.#entries.filter((entry) => entry.key !== key)
          : this.#entries.map((entry) => (entry.key === key ? restored : entry)),
      );
    };
  }

  /** The service has reported the messages under `keys`, by their item or their logged message. */
  public noteReported(keys: ReadonlyMap<string, string>): void {
    this.#publish(
      this.#entries.map((entry) => {
        const queueItemId = keys.get(entry.key);
        return entry.kind === "sent" && queueItemId !== undefined
          ? { ...entry, queueItemId, isReported: true }
          : entry;
      }),
    );
  }

  /** Lets the sent messages under `keys` go: no row in the store's window reads them now. */
  public release(keys: ReadonlySet<string>): void {
    this.#publish(this.#entries.filter((entry) => entry.kind === "failed" || !keys.has(entry.key)));
  }

  /**
   * The send pressed under its key failed: its row leaves and the line stands in its place, or,
   * while the session's view is closed, its row leaves with no line.
   */
  public fail(failed: Omit<FailedSend, "kind">): void {
    this.#returning.delete(failed.key);
    if (this.#hasViewClosed) {
      this.#publish(this.#entries.filter((entry) => entry.key !== failed.key));
      return;
    }
    const failure: FailedSend = { kind: "failed", ...failed };
    this.#publish(
      this.#entries.some((entry) => entry.key === failed.key)
        ? this.#entries.map((entry) => (entry.key === failed.key ? failure : entry))
        : [...this.#entries, failure],
    );
  }

  /**
   * A refused save of the returned words belongs to this press's line even if its view closed.
   * Dismissing or retrying the press retires that right before another row can take the key.
   */
  public returnFailed(failed: Omit<FailedSend, "kind">): (saveFailure?: string) => void {
    const { key } = failed;
    this.fail(failed);
    const attempt: { line: FailedSend } = { line: { ...failed, kind: "failed" } };
    this.#returning.set(key, attempt);
    return (saveFailure) => {
      if (this.#returning.get(key) !== attempt) return;
      this.#returning.delete(key);
      if (!saveFailure) return;
      const relabeled = { ...attempt.line, label: `${failed.label} · ${saveFailure}` };
      this.#publish(
        this.#entries.some((entry) => entry.key === key)
          ? this.#entries.map((entry) =>
              entry.kind === "failed" && entry.key === key ? relabeled : entry,
            )
          : [...this.#entries, relabeled],
      );
    };
  }

  /** A view of the session opened: a send that fails from now on leaves its line. */
  public openView(): void {
    this.#hasViewClosed = false;
  }

  /** The session's last view closed: every failed send's line goes, so a reopen shows none. */
  public closeView(): void {
    this.#hasViewClosed = true;
    if (this.#entries.some((entry) => entry.kind === "failed")) {
      this.#publish(this.#entries.filter((entry) => entry.kind === "sent"));
    }
  }

  #publish(entries: readonly SentMessageEntry[]): void {
    this.#entries = entries;
    this.#changes.emit();
  }
}

/** An acknowledgment can arrive on either stream, even before the create reply. */
export function reportedMessages(
  events: readonly ProjectedSessionEvent[],
  items: readonly QueueItemSummary[],
): ReadonlyMap<string, string> {
  const byKey = new Map<string, string>();
  for (const event of events) {
    if (
      event.kind === "session.message.updated" &&
      event.payload?.["sourceSessionId"] === event.sessionId &&
      event.payload["byPerson"] === true &&
      event.payload["state"] !== "refused"
    ) {
      const id = readWireString(event.payload["messageId"]);
      if (id !== undefined) byKey.set(id, id);
    }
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
