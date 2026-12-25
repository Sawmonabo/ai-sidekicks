import {
  HIGHLIGHT_SOURCE_MAX_BYTES,
  type HighlightLanguage,
} from "@ai-sidekicks/contracts/highlight";
import {
  canHighlight,
  type CodeSpanReader,
} from "#renderer/components/Markdown/highlight/code-span-reader.js";
import { resolveHighlightableLanguage } from "#renderer/components/Markdown/highlight/languages.js";
import type { TranscriptBodyViewport } from "#renderer/components/TranscriptBodyViewport/context.js";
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
  readonly #selection: SyntaxSelection;
  readonly #active = new Map<string, SyntaxBlock>();

  public constructor(
    model: DiffModel,
    reader: CodeSpanReader,
    viewport: TranscriptBodyViewport | undefined,
  ) {
    this.#model = model;
    this.#reader = reader;
    this.#selection = new SyntaxSelection(viewport);
  }

  /** Join the read while the line is drawn, abandoning it when its last line leaves. */
  public watch(
    { fileIndex, hunkIndex, source, side, lineIndex }: SyntaxLocation,
    element: HTMLElement,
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
    let cancel: (() => void) | undefined;
    const release = block.watch(lineIndex - first, (color) => {
      cancel?.();
      cancel = this.#selection.whenFree(element, () => paint(color));
    });
    return () => {
      if (release()) this.#active.delete(key);
      cancel?.();
    };
  }
}

/** Keep the browser's selected text nodes in place as syntax reads finish. */
export class SyntaxSelection {
  readonly #viewport: TranscriptBodyViewport | undefined;
  readonly #selected = new Map<() => void, HTMLElement>();
  #stopListening: (() => void) | undefined;

  public constructor(viewport?: TranscriptBodyViewport) {
    this.#viewport = viewport;
  }

  /** Paint immediately or return a cancellation for the deferred paint. */
  public whenFree(element: HTMLElement | null, paint: () => void): (() => void) | undefined {
    if (!element || !lineSelected(element)) {
      paint();
      return;
    }
    this.#selected.set(paint, element);
    if (!this.#stopListening) this.#listen(element.ownerDocument);
    return () => {
      this.#selected.delete(paint);
      this.#releaseIfEmpty();
    };
  }

  // Share the conversation's selection listener. Review holds one only while a paint waits.
  #listen(owner: Document): void {
    const update = (): void => {
      for (const [apply, line] of this.#selected) {
        if (lineSelected(line)) continue;
        this.#selected.delete(apply);
        apply();
      }
      this.#releaseIfEmpty();
    };
    if (this.#viewport) {
      this.#stopListening = this.#viewport.subscribeToSelection(update);
    } else {
      owner.addEventListener("selectionchange", update);
      this.#stopListening = () => owner.removeEventListener("selectionchange", update);
    }
  }

  #releaseIfEmpty(): void {
    if (this.#selected.size !== 0) return;
    this.#stopListening?.();
    this.#stopListening = undefined;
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
export function syntaxSource(lines: readonly string[]): SyntaxSource | undefined {
  if (lines.length > HIGHLIGHT_SOURCE_MAX_BYTES) return undefined;
  const starts = new Uint32Array(lines.length);
  let length = 0;
  for (const [index, text] of lines.entries()) {
    starts[index] = length;
    length += text.length + 1;
    if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return undefined;
  }
  const source = lines.join("\n");
  return canHighlight(source) ? { source, starts } : undefined;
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

// A large hunk can cover an entire file. Keep its first pass near the mounted rows, with
// enough surrounding lines for multiline constructs even in a narrow viewport.
const HUNK_WINDOW_LINES = 256;

// Inside a hunk window, bound each read independently using only string lengths. Even the
// longest JSON escape takes six bytes per UTF-16 unit. Each line costs two more bytes for
// the escaped newline, or the outer quotes. A longer line gets the exact check on its own.
function hunkWindow(
  lines: readonly DiffLine[],
  side: DiffSide,
  lineIndex: number,
): { first: number; end: number } {
  let first = lineIndex - (lineIndex % HUNK_WINDOW_LINES);
  const end = Math.min(lines.length, first + HUNK_WINDOW_LINES);
  let bytes = 0;
  for (let index = first; index < end; index += 1) {
    const line = lines[index];
    if (!line || !onSide(line, side)) continue;
    let cost = 2;
    for (const segment of line.segments) cost += 6 * segment.text.length;
    if (bytes + cost > HIGHLIGHT_SOURCE_MAX_BYTES) {
      if (index > lineIndex) return { first, end: index };
      bytes = 0;
      first = index;
    }
    bytes += cost;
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

function lineSelected(element: HTMLElement): boolean {
  const selection = element.ownerDocument.getSelection();
  return !!selection && !selection.isCollapsed && selection.getRangeAt(0).intersectsNode(element);
}
