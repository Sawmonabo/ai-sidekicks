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
