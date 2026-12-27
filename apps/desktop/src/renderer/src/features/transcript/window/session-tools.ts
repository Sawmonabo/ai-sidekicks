import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import type { SessionMessageUpdatedPayload } from "@ai-sidekicks/contracts/session/messaging";
import type { SessionToolUpdate } from "@ai-sidekicks/contracts/session/tool";
import type { ToolCallBackgroundedPayload } from "@ai-sidekicks/contracts/event/declared-variants";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type {
  ProjectedTranscriptRow,
  SessionToolActivity,
} from "#renderer/store/session/entities/vocabulary.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import type { PublishedKeyedList } from "./published-keyed-list.js";

/** Join the provider's timing, the tool's answer and delivery changes on one transcript row. */
export class SessionToolRows {
  readonly #calls = new Map<string, number>();
  readonly #invocations = new Map<number, number>();
  readonly #tasks = new Map<string, number>();
  readonly #messages = new Map<string, number>();
  readonly #waiting = new Map<string, SessionMessageUpdatedPayload>();
  readonly #rows: PublishedKeyedList<Row, Row>;
  readonly #updateCall: (position: number, row: Row, source: Row) => void;
  #queue: number | undefined;

  public constructor(
    rows: PublishedKeyedList<Row, Row>,
    updateCall: (position: number, row: Row, source: Row) => void,
  ) {
    this.#rows = rows;
    this.#updateCall = updateCall;
  }

  /** Attach an update to an earlier row or publish it here when the opening is outside the page. */
  public admit(row: Row): Row {
    const payload = projectedPayload(row);
    if (row.type === "session.tool.updated") {
      const update = payload as unknown as SessionToolUpdate;
      return "messageId" in update
        ? this.#message(row, update)
        : this.#merge(row, { call: update }, this.#callPosition(row, update));
    }
    if (row.type !== TOOL_CALL_OPENING_EVENT_TYPE && row.type !== "agent.toolCall.backgrounded")
      return row;
    const run = payload["runId"];
    const id = payload["toolCallId"];
    if (typeof run !== "string" || typeof id !== "string") return row;
    const key = callKey(row, run, id);
    if (row.type === TOOL_CALL_OPENING_EVENT_TYPE) {
      // The provider can reuse an id within the same run. Only a new opening starts a new call.
      const prior = this.#calls.get(key);
      this.#calls.set(key, this.#rows.length);
      this.#invocations.set(row.sequence, this.#rows.length);
      if (prior === undefined) return row;
      const previous = this.#rows.at(prior)!;
      if (!previous.toolResult && !previous.toolHandoff) {
        // With two openings before either handoff, even the order of the
        // handoffs cannot establish which server supplied which task.
        this.#rows.set(prior, { ...previous, toolStatusNeedsServer: "always" });
        return { ...row, toolStatusNeedsServer: "always" };
      }
      return { ...row, toolStatusNeedsServer: "beforeHandoff" };
    }
    const position = this.#calls.get(key);
    if (position === undefined) return row;
    const opening = this.#rows.at(position)!;
    const toolHandoff = payload as unknown as ToolCallBackgroundedPayload;
    this.#tasks.set(structuralKey([key, toolHandoff.taskId]), position);
    this.#updateCall(position, { ...opening, toolHandoff }, row);
    return { ...row, hasToolOpening: true };
  }

  /** A named background result belongs to its handoff even after the call ID is reused. */
  public positionOf(key: string, taskId?: string): number | undefined {
    return taskId === undefined
      ? this.#calls.get(key)
      : this.#tasks.get(structuralKey([key, taskId]));
  }

  /** An ending can arrive after another invocation with the same provider id. */
  public commandPosition(sequence: number | undefined): number | undefined {
    return sequence === undefined ? undefined : this.#invocations.get(sequence);
  }

  /** Release only this command's invocation after the provider result and ending arrive. */
  public forget(key: string, position: number): void {
    this.#invocations.delete(this.#rows.at(position)!.sequence);
    if (this.#calls.get(key) === position) this.#calls.delete(key);
  }

  #callPosition(row: Row, call: { readonly runId?: string; readonly toolCallId?: string }): number {
    if (call.runId === undefined || call.toolCallId === undefined) return this.#rows.length;
    const key = callKey(row, call.runId, call.toolCallId);
    const position = this.#calls.get(key) ?? this.#rows.length;
    this.#calls.set(key, position);
    return position;
  }

  #merge(row: Row, change: SessionToolActivity, position: number): Row {
    if (position === this.#rows.length) return { ...row, sessionTool: change };
    const opening = this.#rows.at(position)!;
    this.#updateCall(
      position,
      { ...opening, sessionTool: { ...opening.sessionTool, ...change } },
      row,
    );
    return { ...row, hasSessionOpening: true };
  }

  #message(row: Row, message: SessionMessageUpdatedPayload): Row {
    // Long calls settle on their own tool row.
    if (message.content?.kind === "taskResult") return row;
    const key = message.sourceSessionId + ":" + message.messageId;
    if (
      message.sourceSessionId === row.sessionId &&
      message.targetSessionId !== row.sessionId &&
      (message.content?.kind === "answer" || message.content?.kind === "wakeUp")
    )
      return row;
    // External events keep their own status and original contents on one row.
    // A webhook can be queued for reasons other than a pause.
    if (message.senderOrigin !== "webhook" && message.sourceSessionId !== row.sessionId) {
      if (message.state === "queued") {
        this.#waiting.set(key, message);
        this.#queue ??= this.#rows.length;
        return this.#merge(row, { waiting: [...this.#waiting.values()] }, this.#queue);
      }
      if (this.#waiting.delete(key) && this.#queue !== undefined) {
        const queue = this.#rows.at(this.#queue)!;
        if (this.#waiting.size === 0) {
          this.#rows.set(this.#queue, { ...queue, hasSessionOpening: true });
          this.#queue = undefined;
        } else {
          this.#merge(row, { waiting: [...this.#waiting.values()] }, this.#queue);
        }
      }
      if (message.state !== "delivered" && message.state !== "replied") return row;
    }
    const known = this.#messages.get(key);
    if (known === undefined && message.content === undefined && message.senderOrigin !== "webhook")
      return row;
    const position = known ?? this.#callPosition(row, message);
    const previous = this.#rows.at(position)?.sessionTool?.message;
    this.#messages.set(key, position);
    const updated =
      previous === undefined
        ? message
        : {
            ...previous,
            ...message,
            attachments:
              message.attachments.length === 0 ? previous.attachments : message.attachments,
          };
    return this.#merge(row, { message: updated }, position);
  }
}

/** A call id may repeat in a later turn or a rerun of the same turn. */
export function callKey(row: Row, run: string, tool: string): string {
  return run + ":" + (row.kind === "run" ? row.epoch : "") + ":" + tool;
}

type Row = ProjectedTranscriptRow;
