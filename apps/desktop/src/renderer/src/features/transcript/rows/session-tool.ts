import type {
  SessionMessageKind,
  SessionMessageUpdatedPayload,
} from "@ai-sidekicks/contracts/session/messaging";
import { formatClockTime, formatCount } from "#renderer/lib/wire/figures.js";
import {
  lastSessionListing,
  type SessionDirectoryState,
} from "#renderer/store/session/directory/state.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { toolResultLine, toolRowHeadingOf } from "./tool-heading.js";
import { isExternalEvent } from "../window/session-tools.js";
import type {
  ProjectedTranscriptRow,
  SessionToolActivity,
} from "#renderer/store/session/entities/vocabulary.js";

/** The visible parts of a session call or an arrival. */
export interface SessionToolReading {
  readonly word: string;
  readonly subject: string;
  readonly result: string;
  readonly body: string | undefined;
  readonly failed: boolean;
  readonly files: readonly string[];
  /** A send or start that returned an answer keeps the request out of the copied reply. */
  readonly reply?: { readonly firstLine: string; readonly request: string } | undefined;
}

/** Answers start open. Lists, reads, sends and a queue open on demand. */
export function sessionToolOpen(row: ProjectedTranscriptRow, toggled: boolean): boolean {
  const activity = row.sessionTool;
  const word = sessionCallWord(row);
  const kind = activity?.message?.content?.kind;
  const answer =
    word === "SessionAsk" ||
    word === "SessionWait" ||
    sentCallOutcome(row)?.firstLine !== undefined ||
    kind === "wakeUp";
  return Boolean(answer) !== toggled;
}

/** Read a held question only from the task that took this opening. A failed task
 * stores its own error in full, without the introduction to a successful answer. */
export function sessionTaskAnswerStart(row: ProjectedTranscriptRow): number | undefined {
  const start = row.sessionTool?.call?.taskAnswerStart;
  const task = row.toolResult?.payload?.taskId;
  if (start === undefined || task === undefined || row.toolHandoff?.taskId !== task)
    return undefined;
  return row.toolResult?.failed ? 0 : start;
}

/** Use the delivery the provider reported even when its tool result arrived later. */
export function sessionToolReading(
  row: ProjectedTranscriptRow,
  directory?: SessionDirectoryState,
  clockLocale?: string,
): SessionToolReading {
  const reading = deliveryOf(row, directory, clockLocale);
  const start = sessionTaskAnswerStart(row);
  const output = row.content?.status === "available" ? row.content.body : undefined;
  const ending = row.toolResult?.failed ? toolRowHeadingOf(row) : undefined;
  if (start !== undefined && output && output.length > start) {
    if (ending?.outcome !== undefined) {
      return {
        ...reading,
        failed: ending.failed,
        result: ending.outcome,
        body: output.slice(start),
      };
    }
    const newline = output.indexOf("\n", start);
    return {
      ...reading,
      failed: ending?.failed ?? false,
      result: output.slice(start, newline < 0 ? output.length : newline),
      body: newline < 0 ? undefined : output.slice(newline + 1),
    };
  }
  // A stop or failure can be the only ending of a waiting call. Preserve any actual reply.
  if (!ending || reading.failed || reading.reply) return reading;
  return { ...reading, failed: ending.failed, result: toolResultLine(ending, undefined) };
}

/** An answer can begin or end with a blank line. Only an absent body omits the break. */
export function sessionToolLines(reading: SessionToolReading, open = true): string[] {
  const { word, result, body, reply } = reading;
  const answer =
    word === "SessionAsk" ||
    word === "SessionWait" ||
    word === "SessionRead" ||
    reply !== undefined;
  if (answer && body !== undefined) return open ? [result, body] : [result];
  const lines = result === "" ? [] : [result];
  if (open && body) lines.push(body);
  return lines;
}

// Delivery can arrive before the session tool's own outcome. Keep the initiating operation.
function sessionCallWord(row: ProjectedTranscriptRow): string | undefined {
  return (
    row.sessionTool?.call?.word ??
    (row.type === TOOL_CALL_OPENING_EVENT_TYPE || row.toolResult
      ? toolRowHeadingOf(row).word
      : undefined)
  );
}

function deliveryOf(
  row: ProjectedTranscriptRow,
  directory?: SessionDirectoryState,
  clockLocale?: string,
): SessionToolReading {
  const { message, waiting, call } = row.sessionTool!;
  if (waiting !== undefined) {
    const senders = peerLabels(
      waiting.map(({ sourceName: name, sourceSessionId: sessionId, senderOrigin }) => ({
        name,
        sessionId,
        hosted: senderOrigin === "hosted",
      })),
      directory,
    );
    const paused = waiting.every((item) => item.queuedForResume);
    const count = `${formatCount(waiting.length)} ${waiting.length === 1 ? "message" : "messages"}`;
    return {
      word: paused ? `${count} waiting · paused` : `${count} waiting`,
      subject: "",
      result: "",
      body: waiting
        .map((item, index) => {
          const peer = senders[index]!;
          const words = wordsOf(item.content, peer);
          return item.content?.kind === "wakeUp" ? words : `${peer} · ${words}`;
        })
        .join("\n"),
      failed: false,
      files: [],
    };
  }
  if (message === undefined || (call?.word === "SessionStart" && call.failed)) {
    return {
      word: call!.word,
      subject: call!.subject,
      result: call!.result ?? "",
      body: call!.body,
      failed: call!.failed,
      files: message?.attachments ?? [],
    };
  }
  if (isExternalEvent(message)) {
    const event = message.content;
    const webhook = message.senderOrigin === "webhook";
    return {
      word: webhook ? "Webhook" : message.sourceName,
      subject: webhook
        ? [message.sourceName, event?.kind === "webhook" && event.event].filter(Boolean).join(" · ")
        : event?.kind === "requestUpdate"
          ? event.body
          : "",
      result: message.state === "queued" ? "Queued" : stateWords(message, message.sourceName),
      body: event ? wordsOf(event, message.sourceName) : "",
      failed: message.state === "refused" || message.state === "notDelivered",
      files: [],
    };
  }
  const receiving = message.senderOrigin !== "hosted" || message.sourceSessionId !== row.sessionId;
  // A tool delivery records the title at selection, including collisions with
  // terminal and remote sessions that the local directory cannot see.
  const peer =
    !receiving && !message.byPerson
      ? `@${message.targetName}`
      : peerLabels(
          [
            receiving
              ? {
                  name: message.sourceName,
                  sessionId: message.sourceSessionId,
                  hosted: message.senderOrigin === "hosted",
                }
              : { name: message.targetName, sessionId: message.targetSessionId, hosted: true },
          ],
          directory,
        )[0]!;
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
      body: split === -1 ? undefined : body.slice(split + 1),
      files,
    };
  }
  const { call: outcome, firstLine } = sentCallOutcome(row) ?? {};
  return {
    word: sessionCallWord(row) ?? "SessionSend",
    subject: (receiving ? "from " : "") + peer + (body === "" ? "" : " · " + body),
    result: (outcome?.result ?? stateWords(message, peer)) + count,
    failed:
      outcome?.failed === true || message.state === "refused" || message.state === "notDelivered",
    body: firstLine !== undefined ? outcome?.body : body,
    files,
    reply: firstLine === undefined ? undefined : { firstLine, request: body },
  };
}

// The directory may arrive after the message or omit a peer, including an archived one.
// Keep the delivered title for absent peers. Repeated sends from one peer are unambiguous.
function peerLabels(
  peers: readonly { readonly name: string; readonly sessionId: string; readonly hosted: boolean }[],
  directory: SessionDirectoryState | undefined,
): string[] {
  const listed = directory && lastSessionListing(directory);
  const titles = new Map<string, string>();
  const onlyId = new Map<string, string | undefined>();
  function remember(title: string, id: string): void {
    if (!onlyId.has(title)) onlyId.set(title, id);
    else if (onlyId.get(title) !== id) onlyId.set(title, undefined);
  }
  for (const entry of listed?.sessions ?? []) {
    const title = sessionDisplayTitleOf(entry).text;
    titles.set(entry.sessionId, title);
    remember(title, entry.sessionId);
  }
  const labels = peers.map(({ name, sessionId, hosted }) => {
    // The daemon resolved terminal aliases and same-name peers together.
    // A transport address cannot distinguish them from a local listing.
    if (!hosted) return name;
    const title = titles.get(sessionId) ?? name;
    remember(title, sessionId);
    return title;
  });
  return labels.map((title, index) =>
    peers[index]!.hosted && onlyId.get(title) === undefined
      ? `@${title} · ${peers[index]!.sessionId}`
      : `@${title}`,
  );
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
      return message.queuedForResume ? `Queued · ${peer} is paused` : "Queued";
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
    case "webhook":
      return [content.body, content.link].filter(Boolean).join("\n");
    case "requestUpdate":
      return content.request.url;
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
