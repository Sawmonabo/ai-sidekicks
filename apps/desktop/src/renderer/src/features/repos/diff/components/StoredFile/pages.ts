// The same byte index serves immutable saved versions and revision-checked working files.
// Only the pages currently being read need per-line offsets.

import { ARTIFACT_CHUNK_MAX_BYTES } from "@ai-sidekicks/contracts/artifacts/ingest";
import { decodeArtifactPayloadText } from "@ai-sidekicks/contracts/artifacts/payload-decoding";
import {
  PROJECT_FILE_VERIFY_WINDOWS,
  type ProjectFileRangeDigest,
  type ProjectFileWindow,
} from "@ai-sidekicks/contracts/repo/git-reads";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { artifactTextBoundary } from "#renderer/services/artifacts/payload-read.js";
import { abandonedReadRefusal } from "#renderer/services/daemon/reply.js";

/** A range of an immutable artifact or of a working file whose bytes must be rechecked. */
export interface FileRange {
  readonly bytes: Uint8Array;
  readonly digest?: string;
}

/** Ranges refer to the exact source selected by the first reply. */
export type ReadBytes = (
  offset: number,
  length: number,
  signal: AbortSignal,
  digest?: string,
) => Promise<FileRange>;

/** A source row. Only lines longer than one display page have continuation rows. */
export interface FileRow {
  readonly number: number;
  readonly continuation: boolean;
  readonly continues: boolean;
  /** The original line ending participates in comparison, even though the view omits it. */
  readonly raw: string;
}

function rowCount(text: string): number {
  let count = 0;
  for (let index = 0; index < text.length; ) {
    count++;
    const end = text.indexOf("\n", index);
    if (end === -1) break;
    index = end + 1;
  }
  return count;
}

// Bound a wrapped row's measured height even when an entire version occupies one line.
const DISPLAY_PAGE_BYTES = 4_096;

/** Seek by displayed row or logical line, keeping at most two decoded pages across the seam. */
export class FilePages {
  readonly #pages: readonly Page[];
  readonly #read: ReadBytes;
  readonly #windows = new Map<number, Uint8Array>();
  readonly #recent = new Map<Page, PageText>();
  public readonly rowCount: number;
  public readonly lineCount: number;

  private constructor(pages: readonly Page[], read: ReadBytes, first: Uint8Array) {
    this.#pages = pages;
    this.#read = read;
    const last = pages.at(-1);
    this.rowCount = last === undefined ? 0 : last.firstRow + last.count;
    this.lineCount = last === undefined ? 0 : last.firstLine + last.count - 1;
    if (pages.length > 0) this.#windows.set(0, first);
  }

  /** Verify UTF-8 and count rows without retaining the scan. A binary version has no pages. */
  public static async open(
    first: FileRange,
    size: number,
    read: ReadBytes,
    signal: AbortSignal,
  ): Promise<FilePages | undefined> {
    const pages: Page[] = [];
    let offset = 0;
    let firstRow = 0;
    let firstLine = 1;
    let split: Page | undefined;
    while (offset < size) {
      const windowStart = offset;
      const { bytes, digest } =
        offset === 0 ? first : await read(offset, ARTIFACT_CHUNK_MAX_BYTES, signal);
      if (isReadAbandoned(signal)) throw new RefusalError(abandonedReadRefusal());
      if (bytes.length !== Math.min(ARTIFACT_CHUNK_MAX_BYTES, size - offset)) {
        throw new Error("The file range was incomplete.");
      }
      const final = offset + bytes.length === size;
      // Omit the initial encoding marker before choosing boundaries. A first long line
      // keeps the same split points after a line is inserted ahead of it.
      let start = 0;
      if (offset === 0 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) {
        start = 3;
        offset = start;
      }
      // A transport range supplies many display pages. Keep the unresolved tail for the
      // next range so a transport boundary never forces a short line to wrap.
      while (start < bytes.length && (final || bytes.length - start >= DISPLAY_PAGE_BYTES)) {
        const part = bytes.subarray(start, start + DISPLAY_PAGE_BYTES);
        const length = pageLength(part, offset + part.length === size);
        const text = decode(part.subarray(0, length), offset);
        if (text === undefined) return undefined;
        const count = rowCount(text);
        if (count > 0) {
          const continues = offset + length < size && !text.endsWith("\n");
          const page: Page = {
            windowStart,
            digest,
            offset,
            length,
            firstRow,
            firstLine,
            count,
            continuation: split !== undefined,
            continues,
          };
          pages.push(page);
          // A long line can share its entire first fragment with a different line. Fold
          // each fragment into the candidate used by the worker, then verify its matches.
          if (continues || split) {
            split ??= page;
            const fragment = text.slice(0, text.indexOf("\n") + 1 || text.length);
            split.candidate = wideHashOf([split.candidate ?? "", fragment]);
            if (!continues) split = undefined;
          }
          firstRow += count;
          firstLine += count - Number(continues);
        }
        offset += length;
        start += length;
      }
    }
    return new FilePages(pages, read, first.bytes);
  }

  /** The first fragment of a one-based logical line, or the end sentinel. */
  public rowOf(line: number): number {
    if (line > this.lineCount) return this.rowCount;
    const page = this.#find(line, true);
    return page.firstRow + line - page.firstLine;
  }

  /** Restore the logical line and continuation nearest a working file's previous top row. */
  public correspondingRow(before: FilePages, row: number): number {
    if (this.lineCount === 0 || before.lineCount === 0) return 0;
    const at = Math.min(row, before.rowCount - 1);
    const page = before.#find(at, false);
    const line = page.firstLine + at - page.firstRow;
    const fragment = at - before.rowOf(line);
    const target = Math.min(line, this.lineCount);
    return Math.min(this.rowOf(target) + fragment, this.rowOf(target + 1) - 1);
  }

  /** Keep a working view mounted when its scan verified every indexed range unchanged. */
  public matchesRanges(before: FilePages): boolean {
    if (this.#pages.length !== before.#pages.length) return false;
    return this.#pages.every((page, index) => {
      const previous = before.#pages[index];
      return page.digest !== undefined && previous?.digest === page.digest;
    });
  }

  /** Reuse the retained digests one bounded group at a time, once per transport window. */
  public *verificationGroups(): Generator<VerificationGroup> {
    let group: ProjectFileRangeDigest[] = [];
    let previous: number | undefined;
    for (const { windowStart, digest } of this.#pages) {
      if (windowStart === previous) continue;
      if (digest === undefined) throw new Error("The file range has no digest.");
      group.push({ offset: windowStart, digest });
      if (group.length === PROJECT_FILE_VERIFY_WINDOWS && isVerificationGroup(group)) {
        yield group;
        group = [];
      }
      previous = windowStart;
    }
    if (isVerificationGroup(group)) yield group;
  }

  /** Preserve a common tail even when an insertion spans many comparison windows. */
  public async sharedTail(
    other: FilePages,
    signal: AbortSignal,
    end = this.lineCount + 1,
    otherEnd = other.lineCount + 1,
    limit = Math.min(end, otherEnd) - 1,
  ): Promise<number> {
    let left = this.rowOf(end);
    let right = other.rowOf(otherEnd);
    let count = 0;
    while (count < limit) {
      const a = await this.#text(this.#find(left - 1, false), signal);
      const b = await other.#text(other.#find(right - 1, false), signal);
      while (count < limit && left > a.page.firstRow && right > b.page.firstRow) {
        const before = a.row(--left - a.page.firstRow);
        const after = b.row(--right - b.page.firstRow);
        if (before.raw !== after.raw || before.continuation !== after.continuation) return count;
        if (!before.continuation) count++;
      }
    }
    return count;
  }

  /** Read a window of displayed rows. Continuations keep the first row's line number. */
  public async rows(first: number, end: number, signal: AbortSignal): Promise<FileRow[]> {
    const rows: FileRow[] = [];
    while (first < end) {
      const page = this.#find(first, false);
      const text = await this.#text(page, signal);
      const until = Math.min(end, page.firstRow + page.count);
      while (first < until) rows.push(text.row(first++ - page.firstRow));
    }
    return rows;
  }

  /** A bounded comparison input. An oversized line gets a candidate key, verified separately. */
  public async tokens(firstLine: number, endLine: number, signal: AbortSignal): Promise<string[]> {
    const tokens: string[] = [];
    let bytes = 0;
    let line = firstLine;
    while (line < endLine) {
      const page = this.#find(line, true);
      const text = await this.#text(page, signal);
      const until = Math.min(endLine, page.firstLine + page.count);
      while (line < until) {
        const raw = text.row(line - page.firstLine).raw;
        const token = page.candidate ? "\0" + page.candidate : raw;
        // At most three UTF-8 bytes per UTF-16 code unit, even for an isolated marker.
        const charge = token.length * 3;
        if (bytes + charge > ARTIFACT_CHUNK_MAX_BYTES) return tokens;
        bytes += charge;
        tokens.push(token);
        line++;
      }
    }
    return tokens;
  }

  /** Verify every fragment, including any final terminator. */
  public async matches(
    line: number,
    other: FilePages,
    otherLine: number,
    signal: AbortSignal,
  ): Promise<boolean> {
    const first = this.rowOf(line);
    const next = other.rowOf(otherLine);
    const count = this.rowOf(line + 1) - first;
    if (other.rowOf(otherLine + 1) - next !== count) return false;
    for (let offset = 0; offset < count; offset++) {
      const [left] = await this.rows(first + offset, first + offset + 1, signal);
      const [right] = await other.rows(next + offset, next + offset + 1, signal);
      if (left?.raw !== right?.raw) return false;
    }
    return true;
  }

  #find(index: number, byLine: boolean): Page {
    let first = 0;
    let end = this.#pages.length;
    while (first < end) {
      const middle = Math.floor((first + end) / 2);
      const page = this.#pages[middle]!;
      const start = byLine ? page.firstLine : page.firstRow;
      if (start + page.count <= index) first = middle + 1;
      else end = middle;
    }
    const page = this.#pages[first];
    if (page === undefined) throw new RangeError("The requested line is outside this version.");
    return page;
  }

  async #text(page: Page, signal: AbortSignal): Promise<PageText> {
    if (isReadAbandoned(signal)) throw new RefusalError(abandonedReadRefusal());
    let held = this.#recent.get(page);
    if (held === undefined) {
      // Reuse one transfer for every page in it, including reverse traversal and seams.
      const { windowStart } = page;
      const bytes =
        this.#windows.get(windowStart) ??
        (await this.#read(windowStart, ARTIFACT_CHUNK_MAX_BYTES, signal, page.digest)).bytes;
      if (isReadAbandoned(signal)) throw new RefusalError(abandonedReadRefusal());
      retain(this.#windows, windowStart, bytes);
      const start = page.offset - windowStart;
      const text = decode(bytes.subarray(start, start + page.length), page.offset);
      if (text === undefined) throw new Error("The stored file changed while reading.");
      held = new PageText(page, text);
    }
    retain(this.#recent, page, held);
    return held;
  }
}

type VerificationGroup = Extract<ProjectFileWindow, { kind: "verify" }>["ranges"];

function isVerificationGroup(group: ProjectFileRangeDigest[]): group is VerificationGroup {
  return group.length > 0 && group.length <= PROJECT_FILE_VERIFY_WINDOWS;
}

interface Page {
  candidate?: string;
  readonly windowStart: number;
  readonly digest: string | undefined;
  readonly offset: number;
  readonly length: number;
  readonly firstRow: number;
  readonly firstLine: number;
  readonly count: number;
  readonly continuation: boolean;
  readonly continues: boolean;
}

/** Offsets are UTF-16 units within one decoded display page. */
class PageText {
  readonly #text: string;
  readonly #starts: Uint32Array;
  public readonly page: Page;

  public constructor(page: Page, text: string) {
    this.page = page;
    this.#text = text;
    this.#starts = new Uint32Array(page.count + 1);
    let offset = 0;
    for (let row = 1; row < page.count; row++) {
      offset = text.indexOf("\n", offset) + 1;
      this.#starts[row] = offset;
    }
    this.#starts[page.count] = text.length;
  }

  public row(index: number): FileRow {
    return {
      number: this.page.firstLine + index,
      continuation: index === 0 && this.page.continuation,
      continues: index === this.page.count - 1 && this.page.continues,
      raw: this.#text.slice(this.#starts[index], this.#starts[index + 1]),
    };
  }
}

// Prefer a complete line. On a longer line leave a partial scalar and a possible CRLF
// for the following window, so every byte belongs to exactly one fragment.
function pageLength(bytes: Uint8Array, final: boolean): number {
  if (final) return bytes.length;
  const boundary = bytes.lastIndexOf(10);
  if (boundary >= 0) return boundary + 1;
  let end = artifactTextBoundary(bytes, bytes.length - 3);
  if (bytes[end - 1] === 13) end--;
  return end;
}

function retain<Key, Value>(cache: Map<Key, Value>, key: Key, value: Value): void {
  cache.delete(key);
  cache.set(key, value);
  const oldest = cache.keys().next();
  if (cache.size > 2 && !oldest.done) cache.delete(oldest.value);
}

function decode(bytes: Uint8Array, offset: number): string | undefined {
  if (bytes.includes(0)) return undefined;
  const content = decodeArtifactPayloadText(bytes, offset);
  return content.status === "text" ? content.text : undefined;
}
