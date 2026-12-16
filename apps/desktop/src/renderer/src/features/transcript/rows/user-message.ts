// A person's message as its row carries it: the `user.message.sent` payload's `message`. The daemon
// stores the event only once its payload parses against its contract, so the row holds the
// message whole.

import type { UserMessageSentPayload } from "@ai-sidekicks/contracts/run/queue";
import { mentionedSessions } from "#renderer/store/session/mentions.js";
import { quotedQuestion } from "#renderer/store/session/events/question-reading.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** The whole message a `user.message.sent` row carries, or `undefined` where its payload holds none. */
export function userMessageTextOf(row: ProjectedTranscriptRow): string | undefined {
  const payload = projectedPayload(row);
  const text = readWireString(payload["message"]);
  const pages = payload["answerPages"] as UserMessageSentPayload["answerPages"];
  if (text === undefined || pages === undefined) return text;
  const lines = text.split("\n");
  let end = 0;
  return pages
    .map(({ prompt, lineBreaks }) => {
      const start = end;
      end += lineBreaks + 1;
      return quotedQuestion(prompt) + lines.slice(start, end).join("\n");
    })
    .join("\n\n");
}

/** Draw only names resolved at send time in the inline code face. Copy retains the original words. */
export function userMessageMarkdownOf(row: ProjectedTranscriptRow): string | undefined {
  const text = userMessageTextOf(row);
  const mentions = projectedPayload(row)["mentions"] as UserMessageSentPayload["mentions"];
  if (text === undefined || !mentions?.length) return text;
  let rest = 0;
  const parts: string[] = [];
  for (const {
    start,
    entry: { text: token },
  } of mentionedSessions(text, mentions)) {
    let width = 1;
    for (const ticks of token.matchAll(/`+/gu)) width = Math.max(width, ticks[0].length + 1);
    const fence = "`".repeat(width);
    parts.push(text.slice(rest, start), fence, " ", token, " ", fence);
    rest = start + token.length;
  }
  parts.push(text.slice(rest));
  return parts.join("");
}
