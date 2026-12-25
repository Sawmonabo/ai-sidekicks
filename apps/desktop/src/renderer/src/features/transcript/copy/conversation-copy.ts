// A copy of the conversation's rows, built a slice at a time so no copy holds a frame however many
// rows it runs across: each row's part in log order, then, whenever a reply is part of it, the
// formatted flavor a part at a time, joined by a blank line into the content of one clipboard
// write. A large body is read in full just before its row and let go once the row's part is read,
// so a copy holds one at a time; an end row's large output is stripped of its escape sequences in
// slices before its part is read. Each reply part's formatted flavor is made by the markdown worker,
// which parses it off the page's thread, and so is a long end row's part read into its text, which,
// copied as markdown, comes with its HTML. A copy holding a large body or a long part hands its
// plain text over first, so a paste right after it never waits on the formatting; any other copy
// is handed over once, both flavors together.
// A copy built in slices is the same bytes as one built at once.

import { toHtml } from "hast-util-to-html";

import { type MarkdownWorkerConnection } from "#renderer/components/Markdown/worker/connection.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { joinIntoPieces, piecesOf, type PiecedText } from "#renderer/lib/text/pieces.js";
import { workInSlices } from "#renderer/lib/work-slices.js";
import type { PiecedTextClipboardContent } from "#renderer/services/platform/clipboard/late-copy.js";
import { type DrawnWindowSource } from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import { projectedContentOf } from "#renderer/store/session/entities/projected-content.js";
import type { ProjectedFullBody } from "#renderer/store/session/entities/vocabulary.js";
import { type FullBodyReads } from "../rows/full-body-reads.js";
import { type RowSelection } from "../viewport/selection/record.js";
import {
  PART_SEPARATOR,
  readRowPart,
  type RowSpanSelection,
  type SelectedPart,
} from "./conversation-selection.js";

/** A large body a copy read in full, held packed, by its row's id; `undefined` for one not read. */
export type FullBodyOf = (rowId: string) => ProjectedFullBody | undefined;

/** The rows a copy runs across, and where each one's text is read. */
export interface ConversationCopyRows {
  /** Ends history and large-body reads when the selection's recipient moves on. */
  readonly signal?: AbortSignal;
  readonly selection: RowSelection;
  /** The keys of the rows the selection runs across, in log order. */
  readonly rowKeys: readonly string[];
  /** An end row as it is drawn, or `undefined` when no drawing of it is kept. */
  readonly endRowElement: (rowKey: string) => Element | undefined;
  /** A whole row's text, its large body as `fullBodyOf` holds it. */
  readonly rowText: (
    rowKey: string,
    fullBodyOf: FullBodyOf,
  ) => SelectedPart | Promise<SelectedPart> | undefined;
  /**
   * The text of a row's body alone, read as `rowText` reads it: at once, or once a long output is
   * stripped of its escape sequences in slices.
   */
  readonly rowBodyText: (
    rowKey: string,
    fullBodyOf: FullBodyOf,
  ) => string | Promise<string> | undefined;
  /** The source a spacer's key names, as it is drawn from or as the copy kept it. */
  readonly drawnSourceOf: (sourceKey: string) => DrawnWindowSource | undefined;
  /** The id of the row whose large body its text reads, which is read in full first. */
  readonly largeBodyRowIdOf: (rowKey: string) => string | undefined;
  /** What a large body is read in full through, or `undefined` where none is read. */
  readonly fullBodyReads: Pick<FullBodyReads, "readFullBody"> | undefined;
  /**
   * What makes a long reply part's formatted flavor, and reads a long end row's part into its text,
   * off the page's thread.
   */
  readonly markdownWorker: Pick<MarkdownWorkerConnection, "html" | "drawnText">;
}

/**
 * Where a copy's build stands: built, holding its content (`undefined` when no row holds
 * copyable text), or not yet.
 */
export type ConversationCopyStep =
  | { readonly isBuilt: true; readonly content: PiecedTextClipboardContent | undefined }
  | { readonly isBuilt: false };

/**
 * One copy of the conversation's rows, built a slice at a time: `buildWhile` builds what one slice
 * has time for, and `finish` builds the rest in slices, reading each large body as its row comes
 * and waiting on the markdown worker for each reply part's formatted flavor. The plain text is
 * whole once every row's part is read, before any formatted flavor is made, so `finish` hands it
 * over first when the copy holds a large body or a long part, and `finishText` builds no further.
 */
export class ConversationCopyBuild {
  readonly #rows: ConversationCopyRows;
  readonly #span: RowSpanSelection;
  /** The large body read in full for the next row, by its row's id. */
  readonly #fullBodyOf: FullBodyOf = (rowId) =>
    this.#fullBody?.rowId === rowId ? this.#fullBody.content : undefined;
  #rowIndex = 0;
  /** The parts read so far that hold text. */
  readonly #parts: SelectedPart[] = [];
  /** The formatted flavor of each part made so far. */
  readonly #partHtml: PiecedText[] = [];
  /** A long plain part's formatted flavor while it is made a piece at a time. */
  #plainHtml: PlainHtmlMaking | undefined;
  /** The large body the next row reads, once it is read in full. */
  #fullBody: { readonly rowId: string; readonly content: ProjectedFullBody } | undefined;
  /** The body text of the next row, an end row reaching a large body, once it is read. */
  #bodyText: { readonly rowKey: string; readonly text: string | undefined } | undefined;
  /** What the build waits on before it goes on, while it waits. */
  #awaited: AwaitedWork | undefined;
  /** Whether every row's part is read, so the copy's plain text is whole. */
  #isTextRead = false;
  /**
   * Whether the copy holds a large body read in full, a part read in slices or by the worker, or a
   * reply part of at least `LONG_REPLY_PART_CHARACTERS`: its plain text is handed over first.
   */
  #isLong = false;
  /** The copy's plain text once every row's part is read; `undefined` when no part holds text. */
  #text: PiecedText | undefined;
  #step: ConversationCopyStep = NOT_BUILT;

  public constructor(rows: ConversationCopyRows) {
    this.#rows = rows;
    const fullBodyOf = this.#fullBodyOf;
    this.#span = {
      selection: rows.selection,
      rowKeys: rows.rowKeys,
      endRowElement: (rowKey) => rows.endRowElement(rowKey),
      rowText: (rowKey) => rows.rowText(rowKey, fullBodyOf),
      rowBodyText: (rowKey) =>
        this.#bodyText?.rowKey === rowKey
          ? this.#bodyText.text
          : bodyTextAtOnce(rows.rowBodyText(rowKey, fullBodyOf)),
      drawnSourceOf: (sourceKey) => rows.drawnSourceOf(sourceKey),
      markdownWorker: rows.markdownWorker,
    };
  }

  /**
   * Builds one part after another while `hasTime` answers true, one at the least, and stops
   * before a row whose large body is still to be read in full or stripped in slices, after a row
   * whose part is read in slices or by the markdown worker, or after a reply part whose formatted
   * flavor it makes.
   */
  public buildWhile(hasTime: () => boolean): ConversationCopyStep {
    this.#step = this.#buildWhile(hasTime);
    return this.#step;
  }

  /**
   * Builds the rest of the copy in slices in `view`, reading each large body in full, one at a
   * time, as its row comes, and each long end row's part and each reply part's formatted flavor
   * through the markdown worker. Once every row's part is read, a copy holding a large body or a
   * long part whose formatted flavor is still to be made hands its plain text to `onText`, then
   * makes the rest; any other copy resolves with both flavors and calls `onText` never. Resolves
   * `undefined` once `isCurrent` answers false, as when a newer copy took over; throws a
   * `RefusalError` when a body's read is refused, or the worker's `Error` when it fails.
   */
  public async finish(
    view: Window,
    isCurrent: () => boolean,
    onText: (text: PiecedText) => void,
  ): Promise<PiecedTextClipboardContent | undefined> {
    if (!(await this.#buildUntil(view, isCurrent, () => this.#isTextRead))) {
      return undefined;
    }
    if (this.#isLong && !this.#step.isBuilt && this.#text !== undefined) {
      onText(this.#text);
    }
    return (await this.#buildUntil(view, isCurrent, () => this.#step.isBuilt))
      ? this.#builtContent()
      : undefined;
  }

  /**
   * Builds the copy's plain text alone in slices in `view`, as `finish` does, making no formatted
   * flavor: `undefined` when no row holds text or once `isCurrent` answers false. Throws as
   * `finish` does.
   */
  public async finishText(view: Window, isCurrent: () => boolean): Promise<PiecedText | undefined> {
    return (await this.#buildUntil(view, isCurrent, () => this.#isTextRead))
      ? this.#text
      : undefined;
  }

  /** Builds in slices until `isEnough` answers true; `false` once `isCurrent` answers false. */
  async #buildUntil(
    view: Window,
    isCurrent: () => boolean,
    isEnough: () => boolean,
  ): Promise<boolean> {
    for (;;) {
      if (isEnough()) {
        return true;
      }
      const isStopped = !(await this.#settleAwaited(isCurrent));
      if (isStopped) {
        return false;
      }
      const isDone = await workInSlices(
        view,
        (hasTime) => {
          this.buildWhile(hasTime);
          return isEnough() || this.#awaited !== undefined;
        },
        () => !isCurrent(),
      );
      if (!isDone) {
        return false;
      }
    }
  }

  /** The content of a built copy. */
  #builtContent(): PiecedTextClipboardContent | undefined {
    return this.#step.isBuilt ? this.#step.content : throwLostPlace("the copy is built");
  }

  #buildWhile(hasTime: () => boolean): ConversationCopyStep {
    const { rowKeys } = this.#rows;
    while (this.#rowIndex < rowKeys.length) {
      if (!this.#readNextRow()) {
        return NOT_BUILT;
      }
      if (!hasTime()) {
        return NOT_BUILT;
      }
    }
    const parts = this.#parts;
    if (!this.#isTextRead) {
      this.#isTextRead = true;
      this.#text = parts.length === 0 ? undefined : textOf(parts);
    }
    const text = this.#text;
    if (text === undefined) {
      return { isBuilt: true, content: undefined };
    }
    if (!parts.some((part) => part.flavor === "markdown")) {
      return { isBuilt: true, content: { text } };
    }
    while (this.#partHtml.length < parts.length) {
      const part = parts[this.#partHtml.length] ?? throwLostPlace("a part follows the last made");
      if (part.flavor === "markdown") {
        if (part.html === undefined) {
          // Only finish() requests formatting. A selection or draft stops at the plain text.
          this.#awaited = { kind: "worker-html", part };
          return NOT_BUILT;
        }
        this.#partHtml.push(part.html);
      } else if (!this.#makePlainHtml(part, hasTime)) {
        return NOT_BUILT;
      }
      if (!hasTime() && this.#partHtml.length < parts.length) {
        return NOT_BUILT;
      }
    }
    return {
      isBuilt: true,
      content: { text, html: joinIntoPieces(this.#partHtml.flatMap((html) => html.pieces)) },
    };
  }

  /**
   * Makes a plain part's formatted flavor a piece of its text at a time while `hasTime` answers
   * true, one piece at the least; `true` once it is made.
   */
  #makePlainHtml(part: SelectedPart, hasTime: () => boolean): boolean {
    const making = this.#plainHtml ?? {
      pieces: part.pieces ?? piecesOf(part.text),
      htmlPieces: [],
    };
    this.#plainHtml = making;
    do {
      const piece =
        making.pieces[making.htmlPieces.length] ?? throwLostPlace("a piece follows the last made");
      making.htmlPieces.push(
        part.preformatted ? toHtml({ type: "text", value: piece }) : plainHtmlOf(piece),
      );
    } while (making.htmlPieces.length < making.pieces.length && hasTime());
    if (making.htmlPieces.length < making.pieces.length) {
      return false;
    }
    const html = part.preformatted
      ? ["<pre><code>", ...making.htmlPieces, "</code></pre>"]
      : ["<p>", ...making.htmlPieces, "</p>"];
    this.#partHtml.push(joinIntoPieces(html));
    this.#plainHtml = undefined;
    return true;
  }

  /**
   * Reads the next row's part, its large body let go after it; `false` when the row's large body
   * is still to be read in full or, at an end row, stripped in slices, reading nothing, or when the
   * part is read in slices or by the markdown worker.
   */
  #readNextRow(): boolean {
    const rowKey =
      this.#rows.rowKeys[this.#rowIndex] ?? throwLostPlace("a row follows the last read");
    const largeBodyRowId = this.#rows.largeBodyRowIdOf(rowKey);
    if (
      this.#rows.fullBodyReads !== undefined &&
      largeBodyRowId !== undefined &&
      this.#fullBody?.rowId !== largeBodyRowId
    ) {
      this.#awaited = { kind: "full-body", rowId: largeBodyRowId };
      return false;
    }
    // An end row's part may reach its large body, which it reads as text, stripped ahead in slices.
    if (
      largeBodyRowId !== undefined &&
      this.#isEndRow(rowKey) &&
      this.#bodyText?.rowKey !== rowKey
    ) {
      const text = this.#rows.rowBodyText(rowKey, this.#fullBodyOf);
      if (text instanceof Promise) {
        this.#awaited = { kind: "body-text", rowKey, text };
        return false;
      }
      this.#bodyText = { rowKey, text };
    }
    const part = readRowPart(this.#span, rowKey);
    this.#fullBody = undefined;
    this.#bodyText = undefined;
    this.#rowIndex += 1;
    if (part instanceof Promise) {
      this.#isLong = true;
      this.#awaited = { kind: "row-part", part };
      return false;
    }
    this.#keep(part);
    return true;
  }

  /** Whether `rowKey` is a row the selection starts or ends inside. */
  #isEndRow(rowKey: string): boolean {
    const { start, end } = this.#rows.selection;
    return (
      (start.at === "row" && start.rowKey === rowKey) || (end.at === "row" && end.rowKey === rowKey)
    );
  }

  /** Keeps `part` when it holds text, read a piece at a time up to its first that does. */
  #keep(part: SelectedPart | undefined): void {
    if (
      part !== undefined &&
      (part.pieces ?? [part.text]).some((piece) =>
        part.preformatted ? piece.length > 0 : piece.trim() !== "",
      )
    ) {
      this.#parts.push(part);
      this.#isLong ||= part.flavor === "markdown" && part.text.length >= LONG_REPLY_PART_CHARACTERS;
    }
  }

  /**
   * Settles what the build waits on: reads the next row's large body in full, waits on the last
   * row's part, read in slices or by the worker, or has the worker make the next part's formatted
   * flavor. `false` once a newer copy took over.
   */
  async #settleAwaited(isCurrent: () => boolean): Promise<boolean> {
    const awaited = this.#awaited;
    if (awaited === undefined) {
      return true;
    }
    if (awaited.kind === "worker-html") {
      if (!isCurrent()) return false;
      const html = await this.#rows.markdownWorker.html(awaited.part.text, awaited.part.pieces);
      if (!isCurrent()) {
        return false;
      }
      this.#partHtml.push(html);
    } else if (awaited.kind === "row-part") {
      const part = await awaited.part;
      if (!isCurrent()) {
        return false;
      }
      this.#keep(part);
    } else if (awaited.kind === "body-text") {
      const text = await awaited.text;
      if (!isCurrent()) {
        return false;
      }
      this.#bodyText = { rowKey: awaited.rowKey, text };
      this.#isLong = true;
    } else {
      const fullBodyReads = this.#rows.fullBodyReads ?? throwLostPlace("a large body has a reader");
      const reply = await fullBodyReads.readFullBody(awaited.rowId, this.#rows.signal);
      if (!isCurrent()) {
        return false;
      }
      if (reply.status === "refused") {
        throw new RefusalError(reply.refusal);
      }
      if (reply.value.status === "unavailable") {
        throw new Error("The selected text is no longer available.");
      }
      this.#fullBody = { rowId: awaited.rowId, content: projectedContentOf(reply.value) };
      this.#isLong = true;
    }
    this.#awaited = undefined;
    return true;
  }
}

/**
 * What a build waits on: the large body the next row reads, to be read in full, an end row's body
 * text, stripped in slices, the last row's part, read in slices or by the markdown worker, or the
 * formatted flavor of the next reply part, which only a formatted copy asks for.
 */
type AwaitedWork =
  | { readonly kind: "full-body"; readonly rowId: string }
  | { readonly kind: "body-text"; readonly rowKey: string; readonly text: Promise<string> }
  | { readonly kind: "row-part"; readonly part: Promise<SelectedPart> }
  | { readonly kind: "worker-html"; readonly part: SelectedPart };

const NOT_BUILT: ConversationCopyStep = { isBuilt: false };

/**
 * The length, in UTF-16 code units, from which a reply part is long: its copy writes the plain text
 * first and adds the formatting once the worker has made it, so a paste right after ⌘C never waits
 * on a long reply's formatting. Measured on a loaded machine, a warm worker handed back a 4 KiB
 * part's formatting in 8.9 ms, within a frame; a shorter part's copy waits for its formatting and
 * writes both flavors at once.
 */
const LONG_REPLY_PART_CHARACTERS = 4096;

/** A long plain part's formatted flavor as it is made: its pieces, and the HTML of each made. */
interface PlainHtmlMaking {
  readonly pieces: readonly string[];
  readonly htmlPieces: string[];
}

/** The text of a copy's parts, a blank line between each, held in pieces. */
function textOf(parts: readonly SelectedPart[]): PiecedText {
  return joinIntoPieces(
    parts.flatMap((part) => [PART_SEPARATOR, ...(part.pieces ?? [part.text])]).slice(1),
  );
}

/**
 * A piece of plain text as the inside of a formatted paragraph, its line breaks kept; the pieces'
 * HTML joined is the whole text's, since each character is escaped alone.
 */
function plainHtmlOf(piece: string): string {
  const lines = piece.split("\n");
  return toHtml({
    type: "root",
    children: lines.flatMap((line, index) => [
      ...(index === 0
        ? []
        : [{ type: "element" as const, tagName: "br", properties: {}, children: [] }]),
      { type: "text" as const, value: line },
    ]),
  });
}

/** A body's text read as its row's part asks for it, which an end row's large body never is. */
function bodyTextAtOnce(text: string | Promise<string> | undefined): string | undefined {
  return text instanceof Promise
    ? throwLostPlace("a body's text is stripped before its row")
    : text;
}

function throwLostPlace(what: string): never {
  throw new Error(`A copy lost its place: ${what}.`);
}
