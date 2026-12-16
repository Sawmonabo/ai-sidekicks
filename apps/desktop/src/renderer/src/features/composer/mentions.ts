import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { AgentQueueItemCreateRequest } from "@ai-sidekicks/contracts/run/queue";
import { matchesMention, mentionedSessions } from "#renderer/store/session/mentions.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";

/** The picker and sender agree on a session's spelling, including names containing spaces. */
export function sessionMentions(
  directory: SessionDirectoryState,
  sender: string | undefined,
): SessionMention[] {
  if (directory.status !== "served") return [];
  const names = new Set<string>();
  const shared = new Set<string>();
  const live = directory.sessions.filter((entry) => entry.state === "active");
  for (const entry of live) {
    const name = sessionDisplayTitleOf(entry).text;
    if (names.has(name)) shared.add(name);
    names.add(name);
  }
  return live
    .filter((entry) => entry.sessionId !== sender)
    .map((entry) => {
      const name = sessionDisplayTitleOf(entry).text;
      const text = "@" + name + (shared.has(name) ? " · " + entry.sessionId : "");
      return { id: entry.sessionId, text, name, activity: entry.activity };
    });
}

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

/** A live session named in the draft, with its id shown only to resolve a shared name. */
interface SessionMention {
  readonly id: SessionId;
  readonly text: string;
  readonly name: string;
  readonly activity: SessionListEntry["activity"];
}
