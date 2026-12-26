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
import {
  diffLineText,
  type ContextStart,
  type DiffFile,
  type DiffLine,
  type DiffModel,
  type DiffSide,
} from "./model.js";
import type { DiffLineRow } from "./rows/model.js";

/** A painted line starts this many UTF-16 units into the source that owns its spans. */
export interface LineSyntax {
  readonly start: number;
  readonly spans: Uint32Array;
}

/** The verified post-image, including UTF-16 starts of pieces on long context lines. */
export interface SyntaxHead {
  readonly lines: readonly string[];
  readonly pieces: ReadonlyMap<number, readonly number[]>;
}

/** Row addresses in one comparison or a temporary window of its expanded context. */
export interface DiffSyntax {
  readonly model: DiffModel;
  readonly sources: SyntaxFiles;
  readonly context?: SyntaxContext;
  readonly selected?: DiffFile;
}

/** Visible hunks and expanded context share one checked read and one parse per file side. */
export class SyntaxFiles {
  readonly #reader: CodeSpanReader;
  readonly #readHead: ReadHead | undefined;
  readonly #owners = new WeakMap<DiffFile["hunks"], { key: string; owner: FileSyntax }>();
  readonly #active = new Map<DiffFile["hunks"], ActiveFile>();

  public constructor(reader: CodeSpanReader, readHead?: ReadHead) {
    this.#reader = reader;
    this.#readHead = readHead;
  }

  /** An unchanged file retains its subscriptions even when a neighbor moves or changes. */
  public forFile({ model, context, selected }: DiffSyntax, index: number): FileSyntax | undefined {
    const file = model.files[index];
    if (!file) return;
    const key = syntaxFileKey(file, model.checkout);
    const held = this.#owners.get(file.hunks);
    if (held?.key === key) return held.owner;
    const owner = new FileSyntax(this.#reader, file, {
      sources: this,
      file: selected ?? context?.file ?? file,
      checkout: model.checkout,
      context,
      key,
    });
    this.#owners.set(file.hunks, { key, owner });
    return owner;
  }

  /** Release all pending work when the last visible block leaves this file. */
  public watch(
    { file, checkout, key }: FileSource,
    side: DiffSide,
    language: HighlightLanguage,
    paint: (source: ColoredSide) => void,
  ): () => void {
    let active = this.#active.get(file.hunks);
    if (!active || active.key !== key) {
      const scope = new ReadScope();
      const { signal } = scope.openRound();
      const source = this.#sources(file, checkout, signal);
      active = { key, scope, signal, source, sides: new Map() };
      this.#active.set(file.hunks, active);
    }
    let reading = active.sides.get(side);
    if (!reading) {
      reading = { listeners: new Set() };
      active.sides.set(side, reading);
      void this.#color(active, side, language, reading);
    }
    reading.listeners.add(paint);
    if (reading.color) paint(reading.color);
    return () => {
      reading.listeners.delete(paint);
      for (const held of active.sides.values()) {
        if (held.listeners.size) return;
      }
      active.scope.abandon();
      if (this.#active.get(file.hunks) === active) this.#active.delete(file.hunks);
    };
  }

  async #sources(
    file: DiffFile,
    checkout: DiffModel["checkout"],
    signal: AbortSignal,
  ): Promise<FileSources | undefined> {
    const paged = file.hunks.some((hunk) => hunk.pages || hunk.batch);
    const whole = !paged || file.syntaxHunks !== undefined;
    if (paged && file.syntaxHunks) {
      const hunks = await file.syntaxHunks(signal);
      if (!hunks || isReadAbandoned(signal)) return;
      file = { ...file, hunks };
    }
    if (file.gap && this.#readHead && file.gap.blobId === file.newBlobId) {
      const head = await this.#readHead(file, checkout, signal);
      if (!head || isReadAbandoned(signal)) return;
      // A large deletion can leave a small, checked head. Only the reverse
      // reconstruction needs the full patch.
      if (!whole) return { head: head.lines, pieces: head.pieces };
      return checkedSources(file, head);
    }
    if (!whole) return;
    // A whole creation or deletion already contains its only side. In particular,
    // a tool patch can contribute text, never permission to read a path.
    const added = file.change.kind === "added";
    if (!added && file.change.kind !== "deleted") return;
    const lines: string[] = [];
    let length = 0;
    for (const hunk of file.hunks) {
      for (const line of hunk.lines) {
        const text = diffLineText(line);
        length += text.length + 2;
        if (
          line.kind !== (added ? "insert" : "delete") ||
          (added ? line.headLineNumber : line.baseLineNumber) !== lines.length + 1 ||
          length > HIGHLIGHT_SOURCE_MAX_BYTES
        )
          return;
        lines.push(text);
      }
    }
    return { [added ? "head" : "base"]: lines, pieces: new Map() };
  }

  async #color(
    active: ActiveFile,
    side: DiffSide,
    language: HighlightLanguage,
    reading: ActiveSide,
  ): Promise<void> {
    const sources = await active.source;
    const lines = sources?.[side];
    if (!sources || !lines || isReadAbandoned(active.signal)) return;
    const color = await readSyntax(this.#reader, language, lines, active.signal);
    if (!color || isReadAbandoned(active.signal)) return;
    reading.color = { ...color, pieces: sources.pieces };
    for (const listener of reading.listeners) listener(reading.color);
  }
}

/** An unchanged head may be compared against a different base or renamed from another language. */
export function syntaxFileKey(file: DiffFile, checkout: DiffModel["checkout"]): string {
  return JSON.stringify([
    checkout,
    file.path,
    file.change,
    file.oldBlobId,
    file.newBlobId,
    file.gap?.tag,
  ]);
}

/** Address a line, or the first line of a shared window, within one file. */
export function syntaxKey(location: SyntaxLocation): string {
  const { hunkIndex, source, side, lineIndex } = location;
  return `${String(hunkIndex)}:${source}:${side}:${String(lineIndex)}`;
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
interface SyntaxLocation extends Pick<DiffLineRow, "hunkIndex" | "source" | "lineIndex"> {
  readonly side: DiffSide;
}

interface SyntaxSource {
  readonly source: string;
  readonly starts: Uint32Array;
}

type ReadHead = (
  file: DiffFile,
  checkout: DiffModel["checkout"],
  signal: AbortSignal,
) => Promise<SyntaxHead | undefined>;

interface FileSources extends Partial<Record<DiffSide, readonly string[]>> {
  readonly pieces: SyntaxHead["pieces"];
}

interface ActiveFile {
  readonly key: string;
  readonly scope: ReadScope;
  readonly signal: AbortSignal;
  readonly source: Promise<FileSources | undefined>;
  readonly sides: Map<DiffSide, ActiveSide>;
}

interface ActiveSide {
  readonly listeners: Set<(source: ColoredSide) => void>;
  color?: ColoredSide;
}

interface ColoredSide extends SyntaxSource {
  readonly spans: Uint32Array;
  readonly pieces: SyntaxHead["pieces"];
}

interface SyntaxContext extends ContextStart {
  readonly file: DiffFile;
  readonly piece: number;
}

interface FileSource {
  readonly key: string;
  readonly sources: SyntaxFiles;
  readonly file: DiffFile;
  readonly checkout: DiffModel["checkout"];
  readonly context: SyntaxContext | undefined;
}

interface BlockFile extends FileSource {
  readonly first: number;
}

// Unchanged runs are shared by both sides. Reverse the changes in order, rejecting
// the full pass if the post-image disagrees with even one hunk or line number.
function checkedSources(file: DiffFile, head: SyntaxHead): FileSources | undefined {
  const base: string[] = [];
  let next = 0;
  let baseNumber = 1;
  let baseLength = 0;
  let ended = false;
  const append = (text: string): void => {
    baseNumber++;
    baseLength += text.length + 2;
    if (baseLength <= HIGHLIGHT_SOURCE_MAX_BYTES) base.push(text);
  };
  for (const hunk of file.hunks) {
    const until = next + (hunk.gap?.count ?? 0);
    if (until > head.lines.length || (ended && next < until)) return;
    while (next < until) append(head.lines[next++] ?? "");
    for (const line of hunk.lines) {
      const text = diffLineText(line);
      if (line.kind !== "delete") {
        if (line.headLineNumber !== next + 1 || head.lines[next] !== text) return;
        next++;
        if (line.noNewlineAtEnd && next !== head.lines.length) return;
      }
      if (line.kind !== "insert") {
        if (ended || line.baseLineNumber !== baseNumber) return;
        append(text);
        ended = line.noNewlineAtEnd === true;
      }
    }
  }
  if (ended && next < head.lines.length) return;
  while (next < head.lines.length) append(head.lines[next++] ?? "");
  return {
    ...(baseLength <= HIGHLIGHT_SOURCE_MAX_BYTES && { base }),
    head: head.lines,
    pieces: head.pieces,
  };
}

async function readSyntax(
  reader: CodeSpanReader,
  language: HighlightLanguage,
  texts: readonly string[],
  signal: AbortSignal,
): Promise<(SyntaxSource & { readonly spans: Uint32Array }) | undefined> {
  const input = syntaxSource(texts);
  if (!input) return;
  const request = { language, source: input.source };
  const spans = await reader.readSpans(request, crypto.randomUUID(), signal);
  if (isReadAbandoned(signal) || !spans) return;
  return { ...input, spans };
}

function fullLineStart(
  color: ColoredSide,
  block: BlockFile,
  side: DiffSide,
  line: DiffLine,
  index: number,
): number | undefined {
  const range = block.context;
  if (!range) {
    if (line.continuation) {
      const start = color.starts[line.continuation[side] - 1];
      return start === undefined ? undefined : start + line.continuation.column;
    }
    const number = side === "head" ? line.headLineNumber : line.baseLineNumber;
    return number === undefined ? undefined : color.starts[number - 1];
  }
  // Continuation rows suppress gutter numbers. Their offsets refer to the same
  // logical line, and byte offsets cannot index UTF-16 spans.
  const head = range.head + block.first + index;
  const number = range[side] + block.first + index;
  const start = color.starts[number - 1];
  const offset = range.piece ? color.pieces.get(head)?.[range.piece] : 0;
  if (start === undefined || offset === undefined) return;
  return start + offset;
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

class FileSyntax {
  readonly #file: DiffFile;
  readonly #reader: CodeSpanReader;
  readonly #source: FileSource;
  readonly #active = new Map<string, SyntaxBlock>();

  public constructor(reader: CodeSpanReader, file: DiffFile, source: FileSource) {
    this.#reader = reader;
    this.#file = file;
    this.#source = source;
  }

  /** Join the read while the line is drawn, abandoning it when its last line leaves. */
  public watch(
    { hunkIndex, source, side, lineIndex }: SyntaxLocation,
    paint: (color: LineSyntax) => void,
  ): (() => void) | undefined {
    const file = this.#file;
    const hunk = file.hunks[hunkIndex];
    if (!hunk || file.binary || file.unreadable || file.patchUnavailable) return;
    const path =
      side === "base" && file.change.kind === "renamed" ? file.change.renamedFrom : file.path;
    const language = fileLanguage(path);
    if (!language) return;
    const lines = source === "preceding-context" ? hunk.precedingContext : hunk.lines;
    const { first, end } = hunkWindow(lines, side, lineIndex);
    const key = syntaxKey({ hunkIndex, source, side, lineIndex: first });
    let block = this.#active.get(key);
    if (!block) {
      block = new SyntaxBlock();
      this.#active.set(key, block);
      block.start(this.#reader, language, lines.slice(first, end), side, {
        ...this.#source,
        first,
      });
    }
    const release = block.watch(lineIndex - first, paint);
    return () => {
      if (release()) this.#active.delete(key);
    };
  }
}

class SyntaxBlock {
  readonly #scope = new ReadScope();
  readonly #listeners = new Set<() => void>();
  readonly #colors = new Map<number, LineSyntax>();
  #release: (() => void) | undefined;

  public start(
    reader: CodeSpanReader,
    language: HighlightLanguage,
    lines: readonly DiffLine[],
    side: DiffSide,
    block: BlockFile,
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
      void readSyntax(reader, language, texts, round.signal).then((excerpt) => {
        if (!round.isCurrent || !excerpt?.spans.length) return;
        indexes.forEach((index, position) => {
          // The full pass may have won the race, including a result with no tokens.
          if (this.#colors.has(index)) return;
          this.#colors.set(index, { start: excerpt.starts[position] ?? 0, spans: excerpt.spans });
        });
        for (const update of this.#listeners) update();
      });
      this.#release = block.sources.watch(block, side, language, (color) => {
        if (!round.isCurrent) return;
        for (const index of indexes) {
          const line = lines[index];
          if (!line) continue;
          const start = fullLineStart(color, block, side, line, index);
          if (start === undefined || !color.source.startsWith(diffLineText(line), start)) continue;
          this.#colors.set(index, { start, spans: color.spans });
        }
        for (const update of this.#listeners) update();
      });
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
      this.#release?.();
      return true;
    };
  }
}
