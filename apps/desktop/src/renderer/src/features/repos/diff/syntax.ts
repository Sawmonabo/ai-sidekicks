import {
  HIGHLIGHT_SOURCE_MAX_BYTES,
  type HighlightLanguage,
} from "@ai-sidekicks/contracts/highlight";
import {
  canHighlight,
  type CodeSpanReader,
} from "#renderer/components/Markdown/highlight/code-span-reader.js";
import { resolveHighlightableLanguage } from "#renderer/components/Markdown/highlight/languages.js";
import { isReadAbandoned, ReadScope } from "#renderer/lib/reads/scope.js";
import { diffLineText, type DiffLine, type DiffModel, type DiffSide } from "./model.js";
import type { DiffLineRow } from "./rows/model.js";

/** A painted line starts this many UTF-16 units into the source that owns its spans. */
export interface LineSyntax {
  readonly start: number;
  readonly spans: Uint32Array;
}

/** Share one read of each visible hunk side. The window's code reader owns the content cache. */
export class DiffSyntax {
  readonly #model: DiffModel;
  readonly #reader: CodeSpanReader;
  readonly #active = new Map<string, SyntaxBlock>();

  public constructor(model: DiffModel, reader: CodeSpanReader) {
    this.#model = model;
    this.#reader = reader;
  }

  /** Join the read while the line is drawn, abandoning it when its last line leaves. */
  public watch(
    { fileIndex, hunkIndex, source, side, lineIndex }: SyntaxLocation,
    paint: (color: LineSyntax) => void,
  ): (() => void) | undefined {
    const file = this.#model.files[fileIndex];
    const hunk = file?.hunks[hunkIndex];
    if (!file || !hunk || file.binary || file.unreadable || file.patchUnavailable) return;
    const path =
      side === "base" && file.change.kind === "renamed" ? file.change.renamedFrom : file.path;
    const language = fileLanguage(path);
    if (!language) return;

    const lines = source === "preceding-context" ? hunk.precedingContext : hunk.lines;
    const { first, end } = hunkWindow(lines, side, lineIndex);
    const key = syntaxKey({ fileIndex, hunkIndex, source, side, lineIndex: first });
    let block = this.#active.get(key);
    if (!block) {
      block = new SyntaxBlock();
      this.#active.set(key, block);
      block.start(this.#reader, language, lines.slice(first, end), side);
    }
    const release = block.watch(lineIndex - first, paint);
    return () => {
      if (release()) this.#active.delete(key);
    };
  }
}

/** Address a line, or the first line of a shared window, within one model. */
export function syntaxKey(location: SyntaxLocation): string {
  const { fileIndex, hunkIndex, source, side, lineIndex } = location;
  return `${String(fileIndex)}:${String(hunkIndex)}:${source}:${side}:${String(lineIndex)}`;
}

/** Resolve files and patch sides with the same language aliases as a fenced block. */
export function fileLanguage(name: string | undefined): HighlightLanguage | undefined {
  return resolveHighlightableLanguage(name?.match(/\.([^./\\\s]+)$/u)?.[1]);
}

/** The same normalized source and offsets for a file and its diff. Oversized input stays plain. */
export function syntaxSource(
  lines: readonly string[],
  continuations?: readonly boolean[],
): SyntaxSource | undefined {
  if (lines.length > HIGHLIGHT_SOURCE_MAX_BYTES) return undefined;
  const starts = new Uint32Array(lines.length);
  let length = 0;
  for (const [index, text] of lines.entries()) {
    if (index > 0 && !continuations?.[index]) length += 1;
    starts[index] = length;
    length += text.length;
    if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return undefined;
  }
  const source = continuations
    ? lines.map((text, index) => (index > 0 && !continuations[index] ? "\n" + text : text)).join("")
    : lines.join("\n");
  return canHighlight(source) ? { source, starts } : undefined;
}

/** Keep syntax stable as the viewport moves, including for multiline constructs. */
export const SYNTAX_WINDOW_LINES = 256;

/**
 * The first row outside one syntax source. Each UTF-16 unit costs at most six JSON bytes,
 * with two more for a separator or the outer quotes. A lone longer line gets the exact
 * check in syntaxSource. A line on the other side costs nothing.
 */
export function syntaxWindowEnd(
  first: number,
  end: number,
  length: (index: number) => number | undefined,
): number {
  let bytes = 0;
  for (let index = first; index < end; index++) {
    const units = length(index);
    if (units === undefined) continue;
    const cost = units * 6 + 2;
    if (bytes > 0 && bytes + cost > HIGHLIGHT_SOURCE_MAX_BYTES) return index;
    bytes += cost;
  }
  return end;
}

/** A row's spot on one side of a hunk, including a split row's paired insertion. */
interface SyntaxLocation extends Pick<
  DiffLineRow,
  "fileIndex" | "hunkIndex" | "source" | "lineIndex"
> {
  readonly side: DiffSide;
}

interface SyntaxSource {
  readonly source: string;
  readonly starts: Uint32Array;
}

function hunkWindow(
  lines: readonly DiffLine[],
  side: DiffSide,
  lineIndex: number,
): { first: number; end: number } {
  let first = lineIndex - (lineIndex % SYNTAX_WINDOW_LINES);
  const until = Math.min(lines.length, first + SYNTAX_WINDOW_LINES);
  const length = (index: number): number | undefined => {
    const line = lines[index];
    if (!line || !onSide(line, side)) return undefined;
    let units = 0;
    for (const segment of line.segments) units += segment.text.length;
    return units;
  };
  let end = syntaxWindowEnd(first, until, length);
  while (end < until && end <= lineIndex) {
    first = end;
    end = syntaxWindowEnd(first, until, length);
  }
  return { first, end };
}

function onSide(line: DiffLine, side: DiffSide): boolean {
  return line.kind !== (side === "base" ? "insert" : "delete");
}

class SyntaxBlock {
  readonly #scope = new ReadScope();
  readonly #listeners = new Set<() => void>();
  readonly #colors = new Map<number, LineSyntax>();

  public start(
    reader: CodeSpanReader,
    language: HighlightLanguage,
    lines: readonly DiffLine[],
    side: DiffSide,
  ): void {
    const round = this.#scope.openRound();
    // Leave discarded mounts and offscreen measurements out of the daemon's queue.
    queueMicrotask(() => {
      if (!round.isCurrent) return;
      const texts: string[] = [];
      const indexes: number[] = [];
      for (const [index, line] of lines.entries()) {
        if (!onSide(line, side)) continue;
        texts.push(diffLineText(line));
        indexes.push(index);
      }
      void this.#read(reader, language, texts, indexes, round.signal);
    });
  }

  /** Release returns true when no reader of this window remains. */
  public watch(index: number, paint: (color: LineSyntax) => void): () => boolean {
    const update = (): void => {
      const color = this.#colors.get(index);
      if (color) paint(color);
    };
    this.#listeners.add(update);
    update();
    return () => {
      this.#listeners.delete(update);
      if (this.#listeners.size > 0) return false;
      this.#scope.abandon();
      return true;
    };
  }

  async #read(
    reader: CodeSpanReader,
    language: HighlightLanguage,
    texts: readonly string[],
    indexes: readonly number[],
    signal: AbortSignal,
  ): Promise<void> {
    const input = syntaxSource(texts);
    if (!input) return;
    const request = { language, source: input.source };
    const spans = await reader.readSpans(request, crypto.randomUUID(), signal);
    if (isReadAbandoned(signal) || !spans?.length) return;
    indexes.forEach((index, position) => {
      this.#colors.set(index, { start: input.starts[position] ?? 0, spans });
    });
    for (const update of this.#listeners) update();
  }
}
