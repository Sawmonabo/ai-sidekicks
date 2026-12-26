import { HIGHLIGHT_SOURCE_MAX_BYTES } from "@ai-sidekicks/contracts/highlight";
import {
  PROJECT_FILE_GAP_LINES,
  PROJECT_FILE_GAP_PIECE_BYTES,
} from "@ai-sidekicks/contracts/repo/git-reads";
import { jsonUtf8ByteLength } from "@ai-sidekicks/contracts/jsonrpc/byte-length";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { CodeSpanReader } from "#renderer/components/Markdown/highlight/code-span-reader.js";
import { isReadAbandoned, ReadScope } from "#renderer/lib/reads/scope.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  unreadableFileReason,
  wholeLineSegments,
  type DiffFile,
  type DiffModel,
  type DiffLine,
} from "./model.js";
import { DiffRowIndex } from "./rows/flat-index.js";
import { type DiffSyntax, SyntaxFiles, syntaxFileKey, type SyntaxHead } from "./syntax.js";

/** The service grants one side of one path. A count of zero checks its length. */
export interface GapRange {
  readonly file: DiffFile;
  readonly checkout: DiffModel["checkout"];
  readonly first: number;
  readonly count: number;
  readonly head: number;
  readonly base: number;
  readonly piece: number;
}

/** Only locations outlive the text window. Most lines occupy exactly one row. */
export interface GapSize {
  readonly total: number;
  readonly unavailable?: string;
  readonly pieces: ReadonlyMap<number, number>;
}

/** One reading for every mounted row of a page. */
export type GapPage =
  | { readonly status: "loading" }
  | PageFailure
  | {
      readonly status: "loaded";
      readonly pieces: ReadonlyMap<number, number>;
      readonly index: DiffRowIndex;
      readonly syntax: DiffSyntax;
    };

type PageFailure = { readonly status: "failed" | "stale" | "unavailable"; readonly words: string };

interface ActivePage {
  readonly scope: ReadScope;
  readonly listeners: Set<(reading: GapPage) => void>;
  reading: GapPage;
}

interface CheckedLines {
  readonly status: "lines";
  readonly total: number;
  readonly lines: readonly string[];
  readonly parts: number;
  readonly lineBytes: number | undefined;
}

const FAILED = { status: "failed", words: "Couldn't load lines" } as const;

/** One reader per comparison. The last visible row releases its page and cancels the read. */
export class GapPages {
  public readonly syntax: SyntaxFiles;
  readonly #bridge: PlatformBridge;
  readonly #sessionId: SessionId;
  readonly #size: (file: DiffFile, size: GapSize) => void;
  readonly #failure: (words: string) => void;
  readonly #active = new Map<string, ActivePage>();
  readonly #unsupported = new WeakMap<NonNullable<DiffFile["gap"]>, GapPage>();

  public constructor(
    bridge: PlatformBridge,
    reader: CodeSpanReader,
    sessionId: SessionId,
    size: (file: DiffFile, size: GapSize) => void,
    failure: (words: string) => void,
  ) {
    this.#bridge = bridge;
    this.#sessionId = sessionId;
    this.#size = size;
    this.#failure = failure;
    this.syntax = new SyntaxFiles(reader, (file, checkout, signal) =>
      this.#syntaxHead(file, checkout, signal),
    );
  }

  /** Readers of an unchanged file keep their owner when another file is replaced or moved. */
  public watch(range: GapRange, show: (reading: GapPage) => void): () => void {
    const key = pageKey(range);
    const current = this.#active.get(key);
    const page: ActivePage = current ?? {
      scope: new ReadScope(),
      listeners: new Set(),
      reading: { status: "loading" },
    };
    this.#active.set(key, page);
    page.listeners.add(show);
    const unavailable = range.file.gap && this.#unsupported.get(range.file.gap);
    if (unavailable) show(unavailable);
    else if (current) show(page.reading);
    else this.#start(page, range);
    return () => {
      page.listeners.delete(show);
      if (page.listeners.size === 0) {
        page.scope.abandon();
        this.#active.delete(key);
      }
    };
  }

  /** Retry transient failures on the original page. A stale grant needs a new comparison. */
  public retry(range: GapRange): void {
    const page = this.#active.get(pageKey(range));
    if (page?.reading.status === "failed") this.#start(page, range);
  }

  #start(page: ActivePage, range: GapRange): void {
    const round = page.scope.openRound();
    const update = (reading: GapPage): void => {
      const grant = range.file.gap;
      if ("words" in reading && (!grant || !this.#unsupported.has(grant))) {
        if (grant && reading.status === "unavailable") {
          this.#unsupported.set(grant, reading);
          this.#size(range.file, { total: 0, pieces: new Map(), unavailable: reading.words });
        }
        this.#failure(reading.words);
      }
      page.reading = reading;
      for (const listener of page.listeners) listener(reading);
    };
    update({ status: "loading" });
    void this.#read(range, round.signal).then(
      (reading) => round.settle(() => update(reading)),
      () => round.settle(() => update(FAILED)),
    );
  }

  // Check the line count before requesting text. Sparse ranges can then skip
  // an oversized insertion without fetching lines beyond each unchanged run.
  async #syntaxHead(
    file: DiffFile,
    checkout: DiffModel["checkout"],
    signal: AbortSignal,
  ): Promise<SyntaxHead | undefined> {
    const initial = await this.#page(file, checkout, 1, 0, 0, signal);
    if (initial.status !== "lines" || isReadAbandoned(signal)) return;
    const { total } = initial;
    const pieces = new Map<number, number[]>();
    let current: CheckedLines = initial;
    let start = 1;
    const prefix: string[] = [];
    const read = async (
      first: number,
      count: number,
      lines: string[] = [],
    ): Promise<readonly string[] | undefined> => {
      if (first < 1 || count < 0 || first + count > total + 1)
        throw new Error("The checked range is outside the file.");
      let length = count * 2;
      // Two JSON bytes for each separator and for the outer quotes.
      if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return;
      while (lines.length < count) {
        signal.throwIfAborted();
        const from = first + lines.length;
        // The whole head can overflow after an eligible unchanged prefix.
        const held = prefix[from - 1];
        if (held !== undefined) {
          length += jsonUtf8ByteLength(held) - 2;
          if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return;
          lines.push(held);
          continue;
        }
        if (from < start || from >= start + current.lines.length) {
          const page = await this.#page(file, checkout, from, count - lines.length, 0, signal);
          if (page.status !== "lines" || page.total !== total)
            throw new Error("The checked file changed.");
          current = page;
          start = from;
        }
        const text = current.lines[from - start];
        if (text === undefined) throw new Error("The checked line is missing.");
        if (length + (current.lineBytes ?? 0) > HIGHLIGHT_SOURCE_MAX_BYTES) return;
        length += jsonUtf8ByteLength(text) - 2;
        if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return;
        if (current.parts === 1) {
          lines.push(text);
          continue;
        }
        const offsets = [0];
        let whole = text;
        for (let piece = 1; piece < current.parts; piece++) {
          signal.throwIfAborted();
          const page = await this.#page(file, checkout, from, 1, piece, signal);
          if (
            page.status !== "lines" ||
            page.total !== total ||
            page.lineBytes !== current.lineBytes ||
            page.lines[0] === undefined
          )
            throw new Error("The checked continuation changed.");
          length += jsonUtf8ByteLength(page.lines[0]) - 2;
          if (length > HIGHLIGHT_SOURCE_MAX_BYTES) return;
          offsets.push(whole.length);
          whole += page.lines[0];
        }
        if (new TextEncoder().encode(whole).byteLength !== current.lineBytes)
          throw new Error("The checked line is incomplete.");
        pieces.set(from, offsets);
        lines.push(whole);
      }
      return lines;
    };
    return { total, lines: await read(1, total, prefix), pieces, read };
  }

  // Both the visible context and the syntax pass must use the original signed grant.
  async #page(
    file: DiffFile,
    checkout: DiffModel["checkout"],
    from: number,
    requested: number,
    piece: number,
    signal: AbortSignal,
  ): Promise<CheckedLines | PageFailure> {
    if (!file.gap) return { status: "unavailable", words: "No unchanged lines available" };
    // An offset continues one oversized line. Only its first piece can open a range.
    const count = piece > 0 ? 1 : Math.min(requested, PROJECT_FILE_GAP_LINES);
    const reply = await callDaemon(
      this.#bridge,
      "project.file.read",
      {
        sessionId: this.#sessionId,
        path: file.path,
        gap: file.gap,
        ...(checkout && { checkout }),
        lines: {
          from,
          count,
          ...(piece > 0 && { offset: piece * PROJECT_FILE_GAP_PIECE_BYTES }),
        },
      },
      { signal },
    );
    if (isReadAbandoned(signal)) return FAILED;
    if (reply.status === "refused") return FAILED;
    const value = reply.value;
    if (value.outcome === "stale") return { status: "stale", words: "File changed" };
    if (value.outcome === "binary") return { status: "unavailable", words: "Binary file" };
    if (value.outcome === "unavailable")
      return { status: "unavailable", words: "Unchanged lines unavailable" };
    if (value.outcome === "unreadable")
      return { status: "unavailable", words: unreadableFileReason(value.reason) };
    if (
      value.outcome !== "lines" ||
      value.firstLine !== from ||
      value.path !== file.path ||
      value.lines.length > count ||
      (value.lines.length > 0 && from + value.lines.length - 1 > value.totalLines) ||
      (!value.lines.length && count > 0 && value.totalLines !== 0)
    )
      return FAILED;
    let parts = 1;
    if (value.lineBytes !== undefined) {
      parts = Math.ceil(value.lineBytes / PROJECT_FILE_GAP_PIECE_BYTES);
      if (
        value.lines.length !== 1 ||
        piece >= parts ||
        value.nextOffset !==
          (piece + 1 < parts ? (piece + 1) * PROJECT_FILE_GAP_PIECE_BYTES : undefined)
      )
        return FAILED;
    } else if (value.nextOffset !== undefined || piece) return FAILED;
    return {
      status: "lines",
      total: value.totalLines,
      lines: value.lines,
      parts,
      lineBytes: value.lineBytes,
    };
  }

  async #read(range: GapRange, signal: AbortSignal): Promise<GapPage> {
    const { file, checkout, first, piece } = range;
    const lines: string[] = [];
    const pieces = new Map<number, number>();
    let total: number | undefined;
    do {
      const from = first + lines.length;
      const count = range.count - lines.length;
      const page = await this.#page(file, checkout, from, count, piece, signal);
      if (isReadAbandoned(signal)) return FAILED;
      if (page.status !== "lines") return page;
      if ((total !== undefined && total !== page.total) || (!page.lines.length && count > 0))
        return FAILED;
      total = page.total;
      // An oversized line travels alone. Keep just this piece, then move directly
      // to the next logical line. Its other pieces load as their own rows enter.
      if (page.parts > 1) pieces.set(from, page.parts);
      lines.push(...page.lines);
    } while (lines.length < range.count);
    this.#size(file, { total, pieces });
    const base = first + range.base - range.head;
    const context = lines.map(
      (text, index): DiffLine => ({
        kind: "context",
        ...(piece === 0 && {
          headLineNumber: first + index,
          baseLineNumber: base + index,
        }),
        segments: wholeLineSegments(text),
      }),
    );
    const model: DiffModel = {
      baseRef: "",
      headRef: "",
      checkout,
      files: [{ ...file, hunks: [{ header: "", precedingContext: context, lines: [] }] }],
    };
    return {
      status: "loaded",
      pieces,
      index: new DiffRowIndex(model),
      syntax: { model, sources: this.syntax, context: { file, head: first, base, piece } },
    };
  }
}

/** The grant identifies the head. A different base or old language needs its own colors. */
export function pageKey(range: GapRange): string {
  return JSON.stringify([
    syntaxFileKey(range.file, range.checkout),
    range.first,
    range.count,
    range.base - range.head,
    range.piece,
  ]);
}
