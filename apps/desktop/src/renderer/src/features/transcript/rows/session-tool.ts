import type {
  SessionMessageKind,
  SessionMessageUpdatedPayload,
} from "@ai-sidekicks/contracts/session/messaging";
import { formatClockTime, formatCount } from "#renderer/lib/wire/figures.js";
import type {
  ProjectedTranscriptRow,
  SessionToolActivity,
} from "#renderer/store/session/entities/vocabulary.js";

/** The visible parts of a session call or an arrival. */
export interface SessionToolReading {
  readonly word: string;
  readonly subject: string;
  readonly result: string;
  readonly body: string;
  readonly failed: boolean;
  readonly files: readonly string[];
  /** A send or start that returned an answer keeps the request out of the copied reply. */
  readonly reply?: { readonly firstLine: string; readonly request: string } | undefined;
}

/** Answers start open. Lists, reads, sends and a paused queue open on demand. */
export function sessionToolOpen(row: ProjectedTranscriptRow, toggled: boolean): boolean {
  const activity = row.sessionTool;
  const word = activity?.call?.word;
  const kind = activity?.message?.content?.kind;
  const answer =
    word === "SessionAsk" ||
    word === "SessionWait" ||
    sentCallOutcome(row)?.firstLine !== undefined ||
    kind === "wakeUp";
  return Boolean(answer) !== toggled;
}

/** Use the delivery the provider reported even when its tool result arrived later. */
export function sessionToolReading(
  row: ProjectedTranscriptRow,
  sharedName = false,
  clockLocale?: string,
): SessionToolReading {
  const { message, waiting, call } = row.sessionTool!;
  if (waiting !== undefined) {
    return {
      word: `${formatCount(waiting.length)} ${waiting.length === 1 ? "message" : "messages"} waiting · paused`,
      subject: "",
      result: "",
      body: waiting
        .map((item) => {
          const peer = "@" + item.sourceName;
          const words = wordsOf(item.content, peer);
          return item.content?.kind === "wakeUp" ? words : `${peer} · ${words}`;
        })
        .join("\n"),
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
  const body = wordsOf(message.content, peer);
  const files = message.attachments;
  const count =
    files.length === 0
      ? ""
      : ` · ${formatCount(files.length)} ${files.length === 1 ? "file" : "files"}`;
  if (message.content?.kind === "reminder") {
    // A zoned reminder appends the machine's zone in brackets after the numeric offset.
    const due = message.content.dueAt.split("[", 1)[0]!;
    return {
      word: "SessionRemind",
      subject: body,
      result:
        call?.result ??
        (clockLocale ? `Set for ${formatClockTime(due, clockLocale, "minute")}` : ""),
      failed: call?.failed ?? false,
      body,
      files,
    };
  }
  if (message.content?.kind === "wakeUp") {
    const outcome = message.content.outcome;
    const split = body.indexOf("\n");
    const first = split === -1 ? body : body.slice(0, split);
    return {
      word: "SessionWait",
      subject: call?.word === "SessionWait" ? call.subject : peer,
      result: first,
      failed: outcome === "failed" || outcome === "deleted" || outcome === "notFound",
      body: split === -1 ? "" : body.slice(split + 1),
      files,
    };
  }
  const { call: outcome, firstLine } = sentCallOutcome(row) ?? {};
  return {
    word: call?.word ?? "SessionSend",
    subject: (receiving ? "from " : "") + peer + (body === "" ? "" : " · " + body),
    result: (outcome?.result ?? stateWords(message, peer)) + count,
    failed:
      outcome?.failed === true || message.state === "refused" || message.state === "notDelivered",
    body: firstLine !== undefined ? (outcome?.body ?? "") : body,
    files,
    reply: firstLine === undefined ? undefined : { firstLine, request: body },
  };
}

function sentCallOutcome(row: ProjectedTranscriptRow):
  | {
      readonly call: SessionToolActivity["call"];
      readonly firstLine: string | undefined;
    }
  | undefined {
  const { message, call } = row.sessionTool ?? {};
  if (
    !call ||
    message?.sourceSessionId !== row.sessionId ||
    (!message.waiting && call.word !== "SessionStart") ||
    (message.state !== "delivered" && message.state !== "sent" && message.state !== "replied")
  )
    return undefined;
  return {
    call,
    firstLine: message.waiting && call.result !== "Waiting" ? call.result : undefined,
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

function wordsOf(content: SessionMessageKind | undefined, peer: string): string {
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
          return `${peer} not found`;
        case "deleted":
          return `${peer} deleted`;
        case "failed":
          return [`${peer} failed`, content.notice].filter(Boolean).join(" · ");
        case "needsPerson":
          return [`${peer} is waiting on you`, content.what].filter(Boolean).join(" · ");
        case "finished":
          return [`${peer} finished`, content.answer].filter(Boolean).join(" · ");
      }
    }
  }
}
