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
      if (
        !current ||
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
  if (canAddress && text.startsWith("@") && !opensWithFile(text)) {
    // A pasted or partially edited disambiguator must never fall back to a shorter name.
    const suffix = /^@[^\n]*? · ([^\s,;:!?)]+)/u.exec(text);
    const id = suffix && readSessionId(suffix[1]?.replace(/\.$/u, "") ?? "");
    if (
      suffix &&
      id &&
      !suffix[0].slice(1).includes(" @") &&
      (to?.sessionId !== id || !to.text.endsWith(" · " + id))
    )
      return "stale";
    if (
      !recipient &&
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
