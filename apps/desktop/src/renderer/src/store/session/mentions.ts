import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionDirectoryState } from "./directory/state.js";
import { sessionDisplayTitleOf } from "./directory/display-title.js";

/** A live session named in the draft, with its id shown only to resolve a shared name. */
export interface SessionMention {
  readonly id: SessionId;
  readonly text: string;
  readonly name: string;
  readonly activity: SessionListEntry["activity"];
}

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

/** Find the longest live spelling at each mention, skipping @ inside a name, path or address. */
export function* mentionedSessions<Entry extends { readonly text: string }>(
  text: string,
  sessions: readonly Entry[],
): Generator<{ start: number; entry: Entry }> {
  let end = 0;
  const names = sessions.toSorted((first, second) => second.text.length - first.text.length);
  for (const match of text.matchAll(/(?<!\S)@/gu)) {
    const start = match.index;
    if (start < end) continue;
    const entry = names.find(({ text: token }) => matchesMention(text, start, token));
    if (entry !== undefined) {
      yield { start, entry };
      end = start + entry.text.length;
    }
  }
}

/** A name ends at whitespace or punctuation, never halfway through another name or a file path. */
export function matchesMention(text: string, start: number, token: string): boolean {
  return (
    text.startsWith(token, start) &&
    /^(?:$|[\s,;:!?)]|\.(?:\s|$))/u.test(text.slice(start + token.length))
  );
}
