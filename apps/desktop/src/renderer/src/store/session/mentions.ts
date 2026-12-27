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

/** A file at the start of a line cannot be a session address. */
export function opensWithFile(text: string): boolean {
  return text.startsWith("@" + FILE_PREFIX) || text.startsWith("@" + QUOTED_FILE_PREFIX);
}

/** Keep a path with spaces together, including literal quotes and backslashes inside it. */
export function fileMention(path: string): string {
  const relative = FILE_PREFIX + path;
  return "@" + (/\s/u.test(path) ? JSON.stringify(relative) : relative);
}

/** A pick survives only while its complete spelling remains in this draft. */
export function pickedFiles(text: string, paths: readonly string[]): string[] {
  if (paths.length === 0) return [];
  const candidates = paths.map((path) => ({ path, text: fileMention(path) }));
  const matches = new Set<string>();
  for (const { entry } of matchedMentions(text, candidates)) matches.add(entry.path);
  return [...matches];
}

/** Show just enough folders to distinguish each path in this list or message. */
export function fileLabels(paths: Iterable<string>): ReadonlyMap<string, string> {
  const labels = new Map<string, string>();
  let shared = [...new Set(paths)].map((path) => ({ path, names: path.split("/") }));
  for (let depth = 1; shared.length > 0; depth++) {
    const counts = new Map<string, number>();
    for (const { path, names } of shared) {
      const label = names.slice(-depth).join("/");
      labels.set(path, label);
      counts.set(label, (counts.get(label) ?? 0) + 1);
    }
    shared = shared.filter(
      ({ path, names }) => names.length > depth && counts.get(labels.get(path) ?? path) !== 1,
    );
  }
  return labels;
}

/** Escape the file prefix in session names, including names that already start with escapes. */
export function sessionMention(name: string, id?: SessionId): string {
  const bare = name.replace(/^@+/u, "");
  return (opensWithFile("@" + bare) ? "@@" : "@") + name + (id ? " · " + id : "");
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
  if (/\s/u.test(query) || query.startsWith(QUOTED_FILE_PREFIX)) return;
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
      const text = sessionMention(name, shared.has(name) ? entry.sessionId : undefined);
      return { id: entry.sessionId, text, name, activity: entry.activity };
    });
}

/** Find the longest resolved spelling at each mention, skipping @ inside a name, path or address. */
export function* matchedMentions<Entry extends { readonly text: string }>(
  text: string,
  candidates: readonly Entry[],
  picked: readonly Entry[] = [],
): Generator<{ start: number; entry: Entry }> {
  let end = 0;
  // A selected short name still owns its words if a longer title now matches the prose.
  const longest = (first: Entry, second: Entry): number => second.text.length - first.text.length;
  const names = picked.toSorted(longest).concat(candidates.toSorted(longest));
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
  if (!text.startsWith(token, start)) return false;
  const tail = text.slice(start + token.length);
  // Commas and colons can belong to a longer path. Keep that unpicked path as text.
  return opensWithFile(token)
    ? /^(?:[.,;:!?)]+)?(?:\s|$)/u.test(tail)
    : /^(?:$|[\s,;:!?)]|\.(?:\s|$))/u.test(tail);
}

// A quoted file occupies one token. Consume escape pairs so a literal backslash before
// the closing quote cannot hide a following session mention.
function* mentionStarts(text: string): Generator<number> {
  const marker = /(?<!\S)@/gu;
  while (marker.test(text)) {
    yield marker.lastIndex - 1;
    if (!text.startsWith(QUOTED_FILE_PREFIX, marker.lastIndex)) continue;
    let cursor = marker.lastIndex + QUOTED_FILE_PREFIX.length;
    while (cursor < text.length) {
      const character = text[cursor++];
      if (character === '"') break;
      if (character === "\\") cursor++;
    }
    marker.lastIndex = cursor;
  }
}
