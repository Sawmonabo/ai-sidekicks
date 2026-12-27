// A version's number is resolved once by the artifact service. Its immutable pages serve
// the file, the comparison worker and the rows the reader returns to after scrolling.

import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { ArtifactReadResponse } from "@ai-sidekicks/contracts/artifacts/operations";
import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import { REQUEST_UNSENDABLE_CODE } from "#shared/daemon/forwarding.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { RefusalError, refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { hashOf } from "#renderer/lib/text/hash.js";
import { isSavedFolder } from "#renderer/lib/wire/artifact.js";
import type { WorkerPort } from "#renderer/lib/worker-port.js";
import {
  readArtifactWindow,
  type ArtifactReadCall,
} from "#renderer/services/artifacts/payload-read.js";
import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { AlignedRun, RunKind } from "../../alignment.js";
import type { VersionPair } from "./comparison.js";
import ComparisonScript from "./comparison.js?worker";
import { FilePages, type FileRow, type ReadBytes } from "./pages.js";

/** The selected manifest, including its position in the history of this path. */
export interface FileVersion {
  readonly id: ArtifactId;
  readonly path: string | undefined;
  readonly name: string | undefined;
  readonly createdAt: string;
  readonly number: number;
  readonly count: number;
  readonly pages: FilePages | undefined;
  /** The manifest survives even if the payload has expired. */
  readonly failure?: Refusal;
}

/** A removed row reads from the preceding version. Other rows belong to the selected one. */
export interface ComparedRow extends FileRow {
  readonly change: RunKind;
}

/** A seekable edit script over one pair of consecutive stored versions. */
export class VersionComparison {
  readonly #previous: FilePages;
  readonly #current: FilePages;
  readonly #blocks: Block[] = [];
  #count = 0;
  #openingRow = 0;
  readonly #target: number | undefined;
  #recent: { block: Block; runs: readonly Run[] } | undefined;
  public readonly previousName: string | undefined;

  private constructor(
    previous: FilePages,
    current: FilePages,
    previousName: string | undefined,
    line: number | undefined,
  ) {
    this.#previous = previous;
    this.#current = current;
    this.previousName = previousName;
    this.#target = line ? current.rowOf(line) : undefined;
  }

  /** Read only the selected manifest's predecessor. Comparing never asks for an editor grant. */
  public static async read(
    bridge: PlatformBridge,
    file: FileVersion,
    line: number | undefined,
    clock: Clock,
    signal: AbortSignal,
  ): Promise<DaemonReply<VersionComparison | undefined>> {
    const result = await readVersion(bridge, file.id, file.number - 1, clock, signal);
    if (result.status === "refused") return result;
    const previous = result.value;
    if (previous.failure) return { status: "refused", refusal: previous.failure };
    if (!previous.pages || !file.pages) return { status: "served", value: undefined };
    const comparison = new VersionComparison(
      previous.pages,
      file.pages,
      previous.path ?? previous.name,
      line,
    );
    const worker = new Alignment(signal);
    try {
      await comparison.#index(worker, signal);
      return { status: "served", value: comparison };
    } catch (error) {
      return { status: "refused", refusal: coerceToRefusal(error, "artifacts") };
    } finally {
      worker.close();
    }
  }

  /** The full comparison height in source rows, including continuation rows. */
  public get rowCount(): number {
    return this.#count;
  }

  /** The requested current line, displaced by preceding removals. */
  public get openingRow(): number {
    return this.#openingRow;
  }

  /** The number column has room for both versions. */
  public get widestNumber(): number {
    return Math.max(this.#current.lineCount, this.#previous.lineCount);
  }

  /** Materialize only the intersections of the displayed window and its source ranges. */
  public async rows(first: number, end: number, signal: AbortSignal): Promise<ComparedRow[]> {
    const rows: ComparedRow[] = [];
    const worker = new Alignment(signal);
    try {
      let index = this.#blockAt(first);
      while (first < end) {
        const block = this.#blocks[index++];
        if (!block) throw new RangeError("The comparison has no such row.");
        const runs = await this.#runs(block, worker, signal);
        let start = block.first;
        for (const run of runs) {
          const stop = start + run.count;
          if (first < stop) {
            const pages = run.kind === "removed" ? this.#previous : this.#current;
            const source = run.first + first - start;
            const until = Math.min(end, stop);
            const slice = await pages.rows(source, source + until - first, signal);
            for (const row of slice) rows.push({ ...row, change: run.kind });
            first = until;
          }
          if (first === end) break;
          start = stop;
        }
      }
      return rows;
    } finally {
      worker.close();
    }
  }

  async #index(worker: Alignment, signal: AbortSignal): Promise<void> {
    const tail = await this.#previous.sharedTail(this.#current, signal);
    const previousEnd = this.#previous.lineCount - tail + 1;
    const currentEnd = this.#current.lineCount - tail + 1;
    let previous = 1;
    let current = 1;
    while (previous < previousEnd && current < currentEnd) {
      const cursor = { previous, current, previousEnd, currentEnd };
      const result = await this.#align(cursor, worker, signal);
      this.#blocks.push({
        first: this.#count,
        // A small edit needs only its ranges. A dense stretch can be replayed from
        // the two line numbers, without retaining a change flag for every file line.
        source: result.runs.length <= 8 ? { runs: result.runs } : { cursor },
      });
      for (const run of result.runs) this.#include(run);
      previous += result.previous;
      current += result.current;
    }
    this.#finish("removed", previous, previousEnd);
    this.#finish("added", current, currentEnd);
    this.#finish("kept", currentEnd, currentEnd + tail);
  }

  #finish(kind: RunKind, start: number, end: number): void {
    if (start === end) return;
    const range = this.#range(kind, start, end);
    this.#blocks.push({ first: this.#count, source: { runs: [range] } });
    this.#include(range);
  }

  #include(run: Run): void {
    const row = this.#target;
    if (
      run.kind !== "removed" &&
      row !== undefined &&
      row >= run.first &&
      row < run.first + run.count
    ) {
      this.#openingRow = this.#count + row - run.first;
    }
    this.#count += run.count;
  }

  #range(kind: RunKind, start: number, end: number): Run {
    const pages = kind === "removed" ? this.#previous : this.#current;
    const first = pages.rowOf(start);
    return { kind, first, count: pages.rowOf(end) - first };
  }

  #blockAt(row: number): number {
    let first = 0;
    let end = this.#blocks.length;
    while (first + 1 < end) {
      const middle = Math.floor((first + end) / 2);
      if (this.#blocks[middle]!.first > row) end = middle;
      else first = middle;
    }
    return first;
  }

  async #runs(block: Block, worker: Alignment, signal: AbortSignal): Promise<readonly Run[]> {
    if ("runs" in block.source) return block.source.runs;
    if (this.#recent?.block === block) return this.#recent.runs;
    const { runs } = await this.#align(block.source.cursor, worker, signal);
    this.#recent = { block, runs };
    return runs;
  }

  async #align(cursor: Cursor, worker: Alignment, signal: AbortSignal): Promise<Stretch> {
    const previous = await this.#previous.tokens(
      cursor.previous,
      Math.min(cursor.previousEnd, cursor.previous + ALIGNMENT_LINES),
      signal,
    );
    const current = await this.#current.tokens(
      cursor.current,
      Math.min(cursor.currentEnd, cursor.current + ALIGNMENT_LINES),
      signal,
    );
    const aligned = await worker.align({ previous, current });
    const more =
      cursor.previous + previous.length < cursor.previousEnd ||
      cursor.current + current.length < cursor.currentEnd;
    // Do not charge a trailing insertion or deletion to a page cut. Restart at the last
    // shared line with both unread tails, unless the whole stretch is different.
    const lastKept = aligned.findLastIndex((run) => run.kind === "kept");
    if (lastKept < 0) return this.#seekMatch(cursor, previous, current, signal);
    const runs: Run[] = [];
    const last = more ? lastKept : aligned.length - 1;
    for (let index = 0; index <= last; index++) {
      const run = aligned[index]!;
      const oldStart = cursor.previous + run.previousStart;
      const oldEnd = cursor.previous + run.previousEnd;
      const newStart = cursor.current + run.nextStart;
      const newEnd = cursor.current + run.nextEnd;
      if (run.kind === "removed") {
        runs.push(this.#range("removed", oldStart, oldEnd));
      } else if (run.kind === "added") {
        runs.push(this.#range("added", newStart, newEnd));
      } else {
        // A candidate beginning with NUL represents a line spanning multiple pages.
        // Its first fragment alone cannot establish equality.
        let start = newStart;
        for (let line = newStart; line < newEnd; line++) {
          if (!current[line - cursor.current]?.startsWith("\0")) continue;
          const oldLine = oldStart + line - newStart;
          if (await this.#current.matches(line, this.#previous, oldLine, signal)) continue;
          if (start < line) runs.push(this.#range("kept", start, line));
          runs.push(this.#range("removed", oldLine, oldLine + 1));
          runs.push(this.#range("added", line, line + 1));
          start = line + 1;
        }
        if (start < newEnd) runs.push(this.#range("kept", start, newEnd));
      }
    }
    const through = aligned[last];
    if (!through) throw new Error("The comparison made no progress.");
    return { runs, previous: through.previousEnd, current: through.nextEnd };
  }

  // Either side can have a change longer than an entire worker input. Advance both scans
  // together, looking for the other side's first window or a later sparse anchor. A hash
  // only nominates a pair. Confirm every fragment and walk back over its unchanged prefix.
  async #seekMatch(
    cursor: Cursor,
    previous: readonly string[],
    current: readonly string[],
    signal: AbortSignal,
  ): Promise<Stretch> {
    const before = new Candidates(this.#previous, cursor.previous, cursor.previousEnd, previous);
    const after = new Candidates(this.#current, cursor.current, cursor.currentEnd, current);
    let left = cursor.previousEnd;
    let right = cursor.currentEnd;
    let shared = 0;
    // Bounded Myers may have found no anchors in a repeated stretch of the initial
    // windows. Check those against one another before advancing either scan.
    let pending = await after.match(current, cursor.current, before, signal);
    while (pending || before.hasMore || after.hasMore) {
      const ahead = pending ?? (await after.seek(before, signal));
      pending = undefined;
      const behind = ahead ? undefined : await before.seek(after, signal);
      const match = ahead ?? behind;
      if (!match) continue;
      left = ahead ? match.other : match.here;
      right = ahead ? match.here : match.other;
      const earlier = await this.#previous.sharedTail(
        this.#current,
        signal,
        left,
        right,
        Math.min(left - cursor.previous, right - cursor.current),
      );
      left -= earlier;
      right -= earlier;
      shared = earlier + 1;
      break;
    }
    const runs: Run[] = [];
    if (left > cursor.previous) runs.push(this.#range("removed", cursor.previous, left));
    if (right > cursor.current) runs.push(this.#range("added", cursor.current, right));
    if (shared > 0) runs.push(this.#range("kept", right, right + shared));
    return {
      runs,
      previous: left + shared - cursor.previous,
      current: right + shared - cursor.current,
    };
  }
}

/** Read the selected version in bounded ranges, including when the very first line is huge. */
export async function readVersion(
  bridge: PlatformBridge,
  artifactId: ArtifactId,
  version: number | undefined,
  clock: Clock,
  signal: AbortSignal,
): Promise<DaemonReply<FileVersion>> {
  const first = await readArtifactWindow(rangeRead(bridge, clock, signal), artifactId, version, 0);
  if (first.status === "refused") {
    // Only the initial selection needs to recover its group. Subsequent steps
    // already have a number and Compare has no independent version controls.
    if (
      version !== undefined ||
      first.refusal.code === REQUEST_UNSENDABLE_CODE ||
      isReadAbandoned(signal)
    )
      return first;
    const stored = await callDaemon(
      bridge,
      "artifact.read",
      { artifactId, payloadSelection: { kind: "none" } },
      { signal },
    );
    return stored.status === "served"
      ? {
          status: "served",
          value: { ...versionOf(stored.value), pages: undefined, failure: first.refusal },
        }
      : first;
  }
  const { reply } = first.value;
  const { manifest, versionNumber } = reply;
  const read: ReadBytes = async (offset, length, rangeSignal) => {
    const result = await readArtifactWindow(
      rangeRead(bridge, clock, rangeSignal),
      manifest.id,
      versionNumber,
      offset,
      length,
      { manifest, versionNumber },
    );
    if (result.status === "refused") throw new RefusalError(result.refusal);
    return result.value;
  };
  try {
    const pages =
      isSavedFolder(manifest) || reply.naturalSize || reply.pdfPreview
        ? undefined
        : await FilePages.open(first.value, manifest.size, read, signal);
    return { status: "served", value: { ...versionOf(reply), pages } };
  } catch (error) {
    return {
      status: "served",
      value: {
        ...versionOf(reply),
        pages: undefined,
        failure: coerceToRefusal(error, "artifacts"),
      },
    };
  }
}

function versionOf({
  manifest,
  workspacePath,
  versionNumber,
  versionCount,
}: ArtifactReadResponse): Omit<FileVersion, "pages" | "failure"> {
  const fileName = manifest.metadata["fileName"];
  return {
    id: manifest.id,
    path: workspacePath,
    name: typeof fileName === "string" ? fileName : undefined,
    createdAt: manifest.createdAt,
    number: versionNumber,
    count: versionCount,
  };
}

// Bound the worker's token count even for a payload made entirely of blank lines. Each input
// is independently limited to one transport window's worth of text.
const ALIGNMENT_LINES = 2048;
const ANCHOR_INTERVAL = ALIGNMENT_LINES / 16;
const ANCHOR_UNITS = 16_384;

interface Cursor {
  readonly previous: number;
  readonly current: number;
  readonly previousEnd: number;
  readonly currentEnd: number;
}

interface Run {
  readonly kind: RunKind;
  readonly first: number;
  readonly count: number;
}

interface Block {
  readonly first: number;
  readonly source: { readonly runs: readonly Run[] } | { readonly cursor: Cursor };
}

interface Stretch {
  readonly runs: readonly Run[];
  readonly previous: number;
  readonly current: number;
}

// Keep the first input's candidates, the current window and sparse anchors behind it.
// A large common block can start partway through an older window and reappear much later
// on the other side. Sample within windows without retaining an index of every line.
class Candidates {
  readonly #pages: FilePages;
  readonly #end: number;
  readonly #lines = new Map<number, number>();
  readonly #window = new Map<number, number>();
  #next: number;

  public constructor(pages: FilePages, start: number, end: number, first: readonly string[]) {
    this.#pages = pages;
    this.#end = end;
    this.#next = start + first.length;
    for (let index = first.length - 1; index >= 0; index--) {
      this.#lines.set(hashOf(first[index]!), start + index);
    }
  }

  public get hasMore(): boolean {
    return this.#next < this.#end;
  }

  public async seek(
    opposite: Candidates,
    signal: AbortSignal,
  ): Promise<{ here: number; other: number } | undefined> {
    if (!this.hasMore) return undefined;
    const first = this.#next;
    const end = Math.min(this.#end, first + ALIGNMENT_LINES);
    const batch = await this.#pages.tokens(first, end, signal);
    this.#next += batch.length;
    // Both scans can meet inside a later batch. Keep it searchable in full until the
    // opposite scan crosses it. Sample by line count and by text size for long lines.
    this.#window.clear();
    let sampled = 0;
    for (let index = batch.length - 1; index >= 0; index--) {
      const key = hashOf(batch[index]!);
      this.#window.set(key, first + index);
      sampled += batch[index]!.length;
      if (index % ANCHOR_INTERVAL === 0 || sampled >= ANCHOR_UNITS) {
        if (!this.#lines.has(key)) this.#lines.set(key, first + index);
        sampled = 0;
      }
    }
    return this.match(batch, first, opposite, signal);
  }

  public async match(
    batch: readonly string[],
    first: number,
    opposite: Candidates,
    signal: AbortSignal,
  ): Promise<{ here: number; other: number } | undefined> {
    for (let index = 0; index < batch.length; index++) {
      const key = hashOf(batch[index]!);
      const here = first + index;
      const other = opposite.#lines.get(key) ?? opposite.#window.get(key);
      if (other === undefined) continue;
      if (await this.#pages.matches(here, opposite.#pages, other, signal)) return { here, other };
      // Never retry the same mismatching long-line candidate throughout a repeated run.
      opposite.#lines.delete(key);
      opposite.#window.delete(key);
    }
    return undefined;
  }
}

// One request at a time. The owning read always closes the worker on completion or abandonment.
class Alignment {
  readonly #signal: AbortSignal;
  #worker: WorkerPort<VersionPair, readonly AlignedRun[]> | undefined;

  public constructor(signal: AbortSignal) {
    this.#signal = signal;
  }

  public align(input: VersionPair): Promise<readonly AlignedRun[]> {
    return new Promise((resolve, reject) => {
      const signal = this.#signal;
      const stop = (): void => {
        signal.removeEventListener("abort", abort);
        if (this.#worker) {
          this.#worker.onmessage = null;
          this.#worker.onerror = null;
          this.#worker.onmessageerror = null;
        }
      };
      const abort = (): void => {
        stop();
        reject(new RefusalError(abandonedReadRefusal()));
      };
      const fail = (): void => {
        stop();
        reject(
          new RefusalError(
            refuse("artifacts", "comparison-failed", "Couldn't compare these versions."),
          ),
        );
      };
      if (isReadAbandoned(signal)) {
        abort();
        return;
      }
      try {
        this.#worker ??= new ComparisonScript();
        const worker = this.#worker;
        signal.addEventListener("abort", abort, { once: true });
        worker.onmessage = ({ data }) => {
          stop();
          resolve(data);
        };
        worker.onerror = fail;
        worker.onmessageerror = fail;
        worker.postMessage(input);
      } catch {
        fail();
      }
    });
  }

  public close(): void {
    this.#worker?.terminate();
    this.#worker = undefined;
  }
}

const ARTIFACT_NOT_FOUND = "artifact.notFound" satisfies RefusalCode;

// A transient failure retries the same immutable range. Invalid requests and missing
// versions are definitive.
// A superseding scroll or version switch cancels the timer as well as an outstanding call.
function rangeRead(bridge: PlatformBridge, clock: Clock, signal: AbortSignal): ArtifactReadCall {
  return async (request) => {
    const retries = new ReadRetries(clock);
    while (!isReadAbandoned(signal)) {
      const result = await callDaemon(bridge, "artifact.read", request, { signal });
      if (
        result.status === "served" ||
        result.refusal.code === ARTIFACT_NOT_FOUND ||
        result.refusal.code === REQUEST_UNSENDABLE_CODE ||
        isReadAbandoned(signal)
      ) {
        return result;
      }
      const retry = await new Promise<boolean>((resolve) => {
        const stop = (): void => {
          retries.cancel();
          resolve(false);
        };
        if (
          retries.noteFailed(() => {
            signal.removeEventListener("abort", stop);
            resolve(true);
          }) === "spent"
        ) {
          resolve(false);
        } else {
          signal.addEventListener("abort", stop, { once: true });
        }
      });
      if (!retry) return result;
    }
    return { status: "refused", refusal: abandonedReadRefusal() };
  };
}
