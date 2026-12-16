import type {
  SessionMessageKind,
  SessionMessageUpdatedPayload,
} from "@ai-sidekicks/contracts/session/messaging";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** The visible parts of a session call or an arrival. */
export interface SessionToolReading {
  readonly word: string;
  readonly subject: string;
  readonly result: string;
  readonly body: string;
  readonly failed: boolean;
  readonly files: readonly string[];
}

/** Answers start open. Lists, reads, sends and a paused queue open on demand. */
export function sessionToolOpen(row: ProjectedTranscriptRow, toggled: boolean): boolean {
  const activity = row.sessionTool;
  const word = activity?.call?.word;
  const kind = activity?.message?.content?.kind;
  const answer =
    word === "SessionAsk" ||
    word === "SessionWait" ||
    (activity?.message?.waiting && activity.call?.body !== undefined) ||
    kind === "wakeUp";
  return Boolean(answer) !== toggled;
}

/** Use the delivery the provider reported even when its tool result arrived later. */
export function sessionToolReading(
  row: ProjectedTranscriptRow,
  sharedName = false,
): SessionToolReading {
  const { message, waiting, call } = row.sessionTool!;
  if (waiting !== undefined) {
    return {
      word: `${formatCount(waiting.length)} ${waiting.length === 1 ? "message" : "messages"} waiting · paused`,
      subject: "",
      result: "",
      body: waiting.map((item) => `@${item.sourceName} · ${wordsOf(item.content)}`).join("\n"),
      failed: false,
      files: [],
    };
  }
  if (message === undefined) {
    return {
      word: call!.word,
      subject: call!.subject,
      result: call!.result ?? "",
      body: call!.body ?? "",
      failed: call!.failed,
      files: [],
    };
  }
  const receiving = message.sourceSessionId !== row.sessionId;
  const name = receiving ? message.sourceName : message.targetName;
  const id = receiving ? message.sourceSessionId : message.targetSessionId;
  const peer = "@" + name + (sharedName ? " · " + id : "");
  const body = wordsOf(message.content);
  const files = message.attachments;
  const count =
    files.length === 0
      ? ""
      : ` · ${formatCount(files.length)} ${files.length === 1 ? "file" : "files"}`;
  const reminder = message.content?.kind === "reminder";
  const wait =
    !receiving &&
    message.waiting &&
    call?.result !== undefined &&
    (message.state === "delivered" || message.state === "sent" || message.state === "replied")
      ? call
      : undefined;
  return {
    word: reminder ? "SessionRemind" : "SessionSend",
    subject: reminder
      ? body
      : (receiving ? "from " : "") + peer + (body === "" ? "" : " · " + body),
    result: reminder ? "" : (wait?.result ?? stateWords(message, peer)) + count,
    failed:
      wait?.failed === true || message.state === "refused" || message.state === "notDelivered",
    body: wait?.body === undefined ? body : body + "\n" + wait.body,
    files,
  };
}

function stateWords(message: SessionMessageUpdatedPayload, peer: string): string {
  switch (message.state) {
    case "queued":
      return `Queued · ${peer} is paused`;
    case "sent":
      return "Sent";
    case "held":
      return "Held by " + peer;
    case "refused":
      return message.reason === undefined ? "Refused" : "Refused · " + message.reason;
    case "notDelivered":
      return "Not delivered";
    case "delivered":
    case "replied":
      return "Delivered";
  }
}

function wordsOf(content: SessionMessageKind | undefined): string {
  switch (content?.kind) {
    case undefined:
    case "taskResult":
      return "";
    case "message":
    case "answer":
      return content.body;
    case "reminder":
      return content.note;
    case "wakeUp": {
      switch (content.outcome) {
        case "notFound":
          return "Session not found";
        case "deleted":
          return "Session deleted";
        case "failed":
          return content.notice;
        case "needsPerson":
          return content.what;
        case "finished":
          return content.answer;
      }
    }
  }
}
