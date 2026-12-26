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

/** An explicit relative path in a draft always designates a file or folder. */
export const FILE_PREFIX = "./";
const QUOTED_FILE_PREFIX = '"' + FILE_PREFIX;

/** Keep a path with spaces together, including literal quotes and backslashes inside it. */
export function fileMention(path: string): string {
  const relative = FILE_PREFIX + path;
  return "@" + (/\s/u.test(path) ? JSON.stringify(relative) : relative);
}

/** Escape the file prefix in session names, including names that already start with escapes. */
export function sessionMention(name: string): string {
  const bare = name.replace(/^@+/u, "");
  return (bare.startsWith(FILE_PREFIX) || bare.startsWith(QUOTED_FILE_PREFIX) ? "@@" : "@") + name;
}

/** The word at the caret that can open the picker, excluding the inside of a picked path. */
export function mentionAtCaret(
  text: string,
  end: number,
):
  | {
      readonly query: string;
      readonly start: number;
      readonly end: number;
    }
  | undefined {
  const before = text.slice(0, end);
  const at = before.lastIndexOf("@");
  if (at < 0) return;
  const query = before.slice(at + 1);
  if (/\s/u.test(query)) return;
  for (const start of mentionStarts(before)) {
    if (start === at) return { query, start, end };
  }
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
      const text = sessionMention(name) + (shared.has(name) ? " · " + entry.sessionId : "");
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
  for (const start of mentionStarts(text)) {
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

// A quoted file occupies one token. Consume escape pairs so a literal backslash before
// the closing quote cannot hide a following session mention.
function* mentionStarts(text: string): Generator<number> {
  const marker = /(?<!\S)@/gu;
  while (marker.test(text)) {
    if (!text.startsWith(QUOTED_FILE_PREFIX, marker.lastIndex)) {
      yield marker.lastIndex - 1;
      continue;
    }
    let cursor = marker.lastIndex + QUOTED_FILE_PREFIX.length;
    while (cursor < text.length) {
      const character = text[cursor++];
      if (character === '"') break;
      if (character === "\\") cursor++;
    }
    marker.lastIndex = cursor;
  }
}
