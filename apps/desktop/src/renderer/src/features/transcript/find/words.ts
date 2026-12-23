import { foldName } from "@ai-sidekicks/contracts/name-fold";
import { DROPPED_SEARCH_MARKS } from "@ai-sidekicks/contracts/transcript/search";

const WORD = /[\p{L}\p{N}][\p{L}\p{N}\p{M}]*/gu;
const DROPPED = new RegExp(`[${String.fromCodePoint(...DROPPED_SEARCH_MARKS)}]`, "gu");

/** One query for a child feed, a local message or the highlights on a mounted row. */
export class FindWords {
  readonly #phrases: Phrase[] = [];
  readonly #width: number;

  public constructor(query: string) {
    const terms = query.split(/\s+/u);
    let width = 0;
    for (const [index, term] of terms.entries()) {
      const parts = Array.from(term.matchAll(WORD), (match) => fold(match[0]));
      if (parts.length === 0) continue;
      this.#phrases.push({ parts, endsInPrefix: index === terms.length - 1 });
      width = Math.max(width, parts.length);
    }
    this.#width = width;
  }

  /** Stop as soon as each phrase has appeared once. */
  public matches(text: string): boolean {
    return this.#read(text);
  }

  /** Every matching token once, in rendered UTF-16 offsets, on a row matching the query. */
  public ranges(text: string): Iterable<WordRange> {
    const marked = new Set<Token>();
    return this.#read(text, marked) ? Array.from(marked).sort((a, b) => a.start - b.start) : [];
  }

  // Only the longest phrase needs to stay in memory as Find passes over a long reply.
  #read(text: string, marked?: Set<Token>): boolean {
    if (this.#width === 0) return false;
    const found = new Set<Phrase>();
    const recent: Token[] = [];
    for (const match of text.matchAll(WORD)) {
      const start = match.index;
      recent.push({ start, end: start + match[0].length, folded: fold(match[0]) });
      if (recent.length > this.#width) recent.shift();
      for (const phrase of this.#phrases) {
        if (marked === undefined && found.has(phrase)) continue;
        const first = recent.length - phrase.parts.length;
        if (first < 0) continue;
        const matches = phrase.parts.every((part, index) => {
          const token = recent[first + index]!.folded;
          return phrase.endsInPrefix && index === phrase.parts.length - 1
            ? token.startsWith(part)
            : token === part;
        });
        if (!matches) continue;
        found.add(phrase);
        if (marked === undefined) {
          if (found.size === this.#phrases.length) return true;
        } else {
          for (let index = first; index < recent.length; index++) marked.add(recent[index]!);
        }
      }
    }
    return found.size === this.#phrases.length;
  }
}

function withoutAccents(word: string): string {
  return word.normalize("NFD").replace(DROPPED, "");
}

function fold(word: string): string {
  if (/^[a-zA-Z0-9]+$/u.test(word)) return word.toLowerCase();
  return withoutAccents(foldName(withoutAccents(word)));
}

interface Phrase {
  readonly parts: readonly string[];
  readonly endsInPrefix: boolean;
}

interface WordRange {
  readonly start: number;
  readonly end: number;
}

interface Token extends WordRange {
  readonly folded: string;
}
