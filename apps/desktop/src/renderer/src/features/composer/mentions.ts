import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  AgentQueueItemCreateRequest,
  SessionMention,
} from "@ai-sidekicks/contracts/run/queue";
import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import {
  matchesMention,
  matchedMentions,
  opensWithFile,
  sessionMention,
  type SessionMention as LiveSession,
} from "#renderer/store/session/mentions.js";

/** Revalidate an opening pick before considering typed names. An inline name only records a link. */
export function addressMessage(
  text: string,
  sessions: LiveSession[],
  canAddress: boolean,
  { recipients = [], mentions = [] }: SessionDraftExtras,
): Pick<AgentQueueItemCreateRequest, "to" | "mentions"> | "ambiguous" | "stale" {
  const [recipient, other] = recipients;
  // A queue return or another failed press may have moved an address away from the start.
  if (recipient && (other || !canAddress || !matchesMention(text, 0, recipient.text)))
    return "stale";
  const live = new Map(sessions.map((entry) => [entry.id, entry]));
  const candidates = sessions.map(({ id, text }) => ({ sessionId: id, text }));
  const picks = [...recipients, ...mentions];
  const named = new Map<SessionId, SessionMention>();
  let to: SessionMention | undefined;
  for (const { start, entry } of matchedMentions(text, candidates, picks)) {
    const session = live.get(entry.sessionId);
    const current =
      session &&
      (entry.text === session.text || entry.text === sessionMention(session.name, session.id));
    if (start === 0 && canAddress) {
      // A separator inside the matched title is part of it. A trailing one needs a full ID.
      if (
        !current ||
        text.startsWith(" ·", entry.text.length) ||
        (recipient && (recipient.sessionId !== entry.sessionId || recipient.text !== entry.text)) ||
        (!recipient &&
          picks.some((pick) => pick.text === entry.text && pick.sessionId !== entry.sessionId))
      )
        return "stale";
      to = entry;
    } else if (current && entry.sessionId !== to?.sessionId) {
      named.set(entry.sessionId, entry);
    }
  }
  if (recipient && !to) return "stale";
  if (canAddress && !recipient && text.startsWith("@") && !opensWithFile(text)) {
    if (!to && hasUnresolvedAddress(text)) return "stale";
    if (
      sessions.some(({ name, text: token }) => {
        const bare = sessionMention(name);
        return (
          token !== bare && bare.length >= (to?.text.length ?? 0) && matchesMention(text, 0, bare)
        );
      })
    )
      return "ambiguous";
  }
  return {
    ...(to ? { to } : {}),
    ...(named.size ? { mentions: [...named.values()] } : {}),
  };
}

// A pasted title can contain spaces and separators. Only a complete ID before the next
// mention or line break identifies an address when the directory no longer knows the title.
function hasUnresolvedAddress(text: string): boolean {
  const [opening] = text.split(/[\r\n]|\s@/u, 1);
  if (!opening || !/^@\S/u.test(opening)) return false;
  for (const [, word] of opening.matchAll(/ · ([^\s,;:!?)]+)/gu)) {
    if (word && readSessionId(word.replace(/\.$/u, ""))) return true;
  }
  return false;
}
