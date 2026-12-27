import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  AgentQueueItemCreateRequest,
  SessionMention,
} from "@ai-sidekicks/contracts/run/queue";
import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import {
  matchesMention,
  matchedMentions,
  opensWithFile,
  sessionMention,
  type SessionMention as LiveSession,
} from "#renderer/store/session/mentions.js";

/** Choose the destination once. Inline picks only resolve links in the remaining words. */
export function addressMessage(
  text: string,
  sessions: LiveSession[],
  canAddress: boolean,
  { recipients = [], mentions = [] }: SessionDraftExtras,
): Pick<AgentQueueItemCreateRequest, "to" | "mentions"> | AddressRefusal {
  const live = new Map(sessions.map((entry) => [entry.id, entry]));
  const to = openingAddress(text, live, canAddress, recipients);
  if (typeof to === "string") return to;

  const candidates = sessions.map(({ id, text }) => ({ sessionId: id, text }));
  const named = new Map<SessionId, SessionMention>();
  const body = to ? text.slice(to.text.length) : text;
  for (const { entry } of matchedMentions(body, candidates, mentions)) {
    if (entry.sessionId !== to?.sessionId && currentMention(entry, live)) {
      named.set(entry.sessionId, entry);
    }
  }
  return {
    ...(to ? { to } : {}),
    ...(named.size ? { mentions: [...named.values()] } : {}),
  };
}

type AddressRefusal = "ambiguous" | "stale";

function openingAddress(
  text: string,
  live: ReadonlyMap<SessionId, LiveSession>,
  canAddress: boolean,
  recipients: readonly SessionMention[],
): SessionMention | AddressRefusal | undefined {
  const [pick, other] = recipients;
  if (!canAddress || !text.startsWith("@") || opensWithFile(text))
    return pick ? "stale" : undefined;
  // A pick fixes both the exact spelling and the endpoint, even when longer names also fit.
  if (pick) {
    if (
      other ||
      !currentMention(pick, live) ||
      !matchesMention(text, 0, pick.text) ||
      text.startsWith(" ·", pick.text.length)
    )
      return "stale";
    return pick;
  }

  // Consider a shared bare name too, so it cannot fall back to a shorter, unique name.
  let best: SessionMention | undefined;
  let ambiguous = false;
  for (const session of live.values()) {
    const bare = sessionMention(session.name);
    if (!matchesMention(text, 0, bare)) continue;
    const full = sessionMention(session.name, session.id);
    const token = matchesMention(text, 0, full) ? full : bare;
    if (best && token.length < best.text.length) continue;
    if (best?.text === token) {
      ambiguous = true;
      continue;
    }
    best = { sessionId: session.id, text: token };
    ambiguous = token === bare && session.text !== bare;
  }
  if (ambiguous) return "ambiguous";
  if (hasUnresolvedAddress(text, best)) return "stale";
  return best;
}

function currentMention(pick: SessionMention, live: ReadonlyMap<SessionId, LiveSession>): boolean {
  const session = live.get(pick.sessionId);
  return (
    session !== undefined &&
    (pick.text === sessionMention(session.name) ||
      pick.text === sessionMention(session.name, session.id))
  );
}

// A pasted title may be longer than a surviving prefix. Check for an unconsumed ID
// only on the opening line and before another mention.
function hasUnresolvedAddress(text: string, best: SessionMention | undefined): boolean {
  if (!/^@\S/u.test(text)) return false;
  const tail = text.slice(best?.text.length ?? 0);
  if (tail.startsWith(" ·")) return true;
  const [opening] = tail.split(/[\r\n]|\s@/u, 1);
  if (!opening) return false;
  for (const [word] of opening.matchAll(/(?<= · )[^\s,;:!?)]+/gu)) {
    const id = word.replace(/\.$/u, "");
    // Pasted text has no saved pick. The first UUID group and dash distinguish
    // an address, even if unfinished, from ordinary words after a separator.
    if (/^[\da-f]{8}-[\da-f-]*$/iu.test(id)) return true;
  }
  return false;
}
