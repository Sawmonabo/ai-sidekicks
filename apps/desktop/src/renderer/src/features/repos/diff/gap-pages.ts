import {
  PROJECT_FILE_GAP_LINES,
  PROJECT_FILE_GAP_PIECE_BYTES,
} from "@ai-sidekicks/contracts/repo/git-reads";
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
import { DiffSyntax } from "./syntax.js";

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
  | { readonly status: "failed" | "stale" | "unavailable"; readonly words: string }
  | {
      readonly status: "loaded";
      readonly pieces: ReadonlyMap<number, number>;
      readonly index: DiffRowIndex;
      readonly syntax: DiffSyntax;
    };

interface ActivePage {
  readonly scope: ReadScope;
  readonly listeners: Set<(reading: GapPage) => void>;
  reading: GapPage;
}

const FAILED = { status: "failed", words: "Couldn't load lines" } as const;

/** One reader per comparison. The last visible row releases its page and cancels the read. */
export class GapPages {
  readonly #bridge: PlatformBridge;
  readonly #reader: CodeSpanReader;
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
    this.#reader = reader;
    this.#sessionId = sessionId;
    this.#size = size;
    this.#failure = failure;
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

  async #read(range: GapRange, signal: AbortSignal): Promise<GapPage> {
    const { file, checkout, first, piece } = range;
    if (!file.gap) return { status: "unavailable", words: "No unchanged lines available" };
    const lines: string[] = [];
    const pieces = new Map<number, number>();
    let total: number | undefined;
    do {
      const from = first + lines.length;
      const count = Math.min(PROJECT_FILE_GAP_LINES, range.count - lines.length);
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
        (total !== undefined && total !== value.totalLines) ||
        value.lines.length > count ||
        (!value.lines.length && count > 0)
      )
        return FAILED;
      total = value.totalLines;
      // An oversized line travels alone. Keep just this piece, then move directly
      // to the next logical line. Its other pieces load as their own rows enter.
      if (value.lineBytes !== undefined) {
        const parts = Math.ceil(value.lineBytes / PROJECT_FILE_GAP_PIECE_BYTES);
        if (
          value.lines.length !== 1 ||
          piece >= parts ||
          value.nextOffset !==
            (piece + 1 < parts ? (piece + 1) * PROJECT_FILE_GAP_PIECE_BYTES : undefined)
        )
          return FAILED;
        pieces.set(from, parts);
      } else if (value.nextOffset !== undefined || piece) return FAILED;
      lines.push(...value.lines);
    } while (lines.length < range.count);
    this.#size(file, { total, pieces });
    const context = lines.map(
      (text, index): DiffLine => ({
        kind: "context",
        ...(piece === 0 && {
          headLineNumber: first + index,
          baseLineNumber: first + index + range.base - range.head,
        }),
        segments: wholeLineSegments(text),
      }),
    );
    const model: DiffModel = {
      baseRef: "",
      headRef: "",
      files: [{ ...file, hunks: [{ header: "", precedingContext: context, lines: [] }] }],
    };
    return {
      status: "loaded",
      pieces,
      index: new DiffRowIndex(model),
      syntax: new DiffSyntax(model, this.#reader),
    };
  }
}

/** The signed grant follows the file through reordering and changes when its source changes. */
export function pageKey(range: GapRange): string {
  return JSON.stringify([
    range.file.gap?.tag,
    range.first,
    range.count,
    range.base - range.head,
    range.piece,
  ]);
}
