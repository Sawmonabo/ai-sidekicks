import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { AgentQueueItemCreateRequest } from "@ai-sidekicks/contracts/run/queue";
import {
  matchesMention,
  mentionedSessions,
  type SessionMention,
} from "#renderer/store/session/mentions.js";

/** Only the opening address redirects a send. A mention in a sentence leaves the lead in place. */
export function addressMessage(
  text: string,
  sessions: SessionMention[],
  canAddress: boolean,
): Pick<AgentQueueItemCreateRequest, "to" | "mentions"> | undefined {
  const names = new Map<SessionId, string>();
  let to: SessionId | undefined;
  for (const { start, entry } of mentionedSessions(text, sessions)) {
    if (start === 0 && canAddress) to = entry.id;
    else if (entry.id !== to) names.set(entry.id, entry.text);
  }
  if (
    to === undefined &&
    canAddress &&
    sessions.some(
      ({ name, text: token }) => token !== "@" + name && matchesMention(text, 0, "@" + name),
    )
  )
    return undefined;
  const mentions = [...names].map(([sessionId, text]) => ({ sessionId, text }));
  return {
    ...(to === undefined ? {} : { to }),
    ...(mentions.length === 0 ? {} : { mentions }),
  };
}
