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
import { diffLineText, type ContextStart, type DiffLine, type DiffSide } from "./line.js";
import type { DiffModel, DiffFile } from "./model.js";
import { jsonUtf8ByteLength } from "@ai-sidekicks/contracts/jsonrpc/byte-length";
import type { PatchRegion } from "./hunk/source.js";
import { patchSource } from "./hunk/bands.js";
import type { DiffLineRow } from "./rows/model.js";

/** A painted line starts this many UTF-16 units into the source that owns its spans. */
export interface LineSyntax {
  readonly start: number;
  readonly spans: Uint32Array;
}

/** When only the base fits, keep the signed reader for unchanged ranges. */
export interface SyntaxHead {
  readonly total: number;
  readonly lines: readonly string[] | undefined;
  readonly read: (first: number, count: number) => Promise<readonly string[] | undefined>;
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
      patchSource(file.hunks)?.onLoss(signal, () => scope.abandon());
      // A stale, unavailable or inconsistent source leaves the hunk coloring in place.
      const source = this.#sources(file, checkout, signal).catch(() => undefined);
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
    if (reading.color && !isReadAbandoned(active.signal)) paint(reading.color);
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
    if (file.gap && this.#readHead && file.gap.blobId === file.newBlobId) {
      const head = await this.#readHead(file, checkout, signal);
      if (!head || isReadAbandoned(signal)) return;
      return checkedSources(file, signal, head);
    }
    // Whole creations and deletions supply their only side. In particular,
    // provider patches may contribute text but can never grant file access.
    if (file.change.kind === "added" || file.change.kind === "deleted")
      return checkedSources(file, signal);
    return;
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

// An inline patch and the selected Git checkpoints share one pair of cursors.
// The signed reader supplies only the post-image. Its unchanged runs plus the
// original lines in the patch are the complete base, even for a huge insertion.
async function checkedSources(
  file: DiffFile,
  signal: AbortSignal,
  head?: SyntaxHead,
): Promise<FileSources | undefined> {
  const source = patchSource(file.hunks);
  const added = file.change.kind === "added";
  const pieces: SyntaxHead["pieces"] = head?.pieces ?? new Map();
  const checked = head?.lines && { head: head.lines, pieces };
  let expected: number | undefined;
  if (head && file.counts) expected = head.total - file.counts.insertions + file.counts.deletions;
  else if (source && file.counts) expected = added ? file.counts.insertions : file.counts.deletions;
  if (expected !== undefined && expected < 0) return;
  if (expected !== undefined && expected * 2 > HIGHLIGHT_SOURCE_MAX_BYTES) return checked;

  const result: string[] = [];
  let length = 0;
  let base = 1;
  let next = 1;
  let ended = false;
  const append = (text: string): boolean => {
    if (text.length > HIGHLIGHT_SOURCE_MAX_BYTES) return false;
    // Per-line quotes cost the same as each escaped newline and the outer quotes.
    length += jsonUtf8ByteLength(text);
    if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return false;
    result.push(text);
    return true;
  };
  const unchanged = async (count: number): Promise<boolean> => {
    if (!head || ended || count < 0 || next + count > head.total + 1)
      throw new Error("The patch gap disagrees with the checked file.");
    const shared = head.lines?.slice(next - 1, next - 1 + count) ?? (await head.read(next, count));
    if (!shared) return false;
    for (const text of shared) if (!append(text)) return false;
    base += count;
    next += count;
    return true;
  };

  const sparse = !!head && !head.lines;
  const regions = source ? source.regions(sparse, signal) : inlineRegions(file);
  // Old lines are slices of decoded blocks. When those blocks also contain large
  // insertions, keep only the original text alive between iterations.
  const encoder = new TextEncoder();
  const decoder = new TextDecoder("utf-8", { ignoreBOM: true });
  for await (const region of regions) {
    signal.throwIfAborted();
    const gap = region.newStart - next;
    if (region.oldStart - base !== gap || gap < 0 || (gap && (!head || ended))) return;
    if (gap && !(await unchanged(gap))) return checked;
    const oldEnd = region.oldStart + region.oldLines;
    const newEnd = region.newStart + region.newLines;
    if (head && newEnd > head.total + 1) return;
    if (!region.lines) {
      if (region.oldLines || !head || head.lines) return checked;
      if (region.unterminated && newEnd !== head.total + 1) return;
      next = newEnd;
      continue;
    }
    let context: readonly string[] | undefined;
    let from = 0;
    for (const [index, line] of region.lines.entries()) {
      const text = diffLineText(line);
      if (!head && line.kind !== (added ? "insert" : "delete")) return;
      if (line.kind !== "delete") {
        if (line.headLineNumber !== next) return;
        if (head) {
          if (line.noNewlineAtEnd && next !== head.total) return;
          if (head.lines && head.lines[next - 1] !== text) return;
          if (!head.lines && line.kind === "context") {
            if (!context || next >= from + context.length) {
              let end = index + 1;
              while (region.lines[end]?.kind === "context") end++;
              from = next;
              context = await head.read(from, end - index);
            }
            if (context?.[next - from] !== text) return;
          }
        }
        next++;
      }
      if (line.kind !== "insert") {
        if (line.baseLineNumber !== base) return;
        base++;
      }
      if (added || line.kind !== "insert") {
        if (ended) return;
        const original =
          source && sparse && region.newLines && text ? decoder.decode(encoder.encode(text)) : text;
        if (!append(original)) return checked;
        ended = line.noNewlineAtEnd === true;
      }
    }
    if (oldEnd !== base || newEnd !== next) return;
  }
  if (head && next <= head.total && !(await unchanged(head.total + 1 - next))) return checked;
  if (expected !== undefined && result.length !== expected) return;
  return { ...checked, [added ? "head" : "base"]: result, pieces };
}

function* inlineRegions(file: DiffFile): Generator<PatchRegion> {
  let oldStart = 1,
    newStart = 1;
  for (const hunk of file.hunks) {
    const gap = hunk.gap?.count ?? 0;
    oldStart += gap;
    newStart += gap;
    let oldLines = 0,
      newLines = 0;
    for (const line of hunk.lines) {
      if (line.kind !== "insert") oldLines++;
      if (line.kind !== "delete") newLines++;
    }
    yield { oldStart, newStart, oldLines, newLines, lines: hunk.lines };
    oldStart += oldLines;
    newStart += newLines;
  }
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
