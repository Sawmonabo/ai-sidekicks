// Review indexes a pinned Git comparison. Tool patches still arrive as whole text
// or raw fallback and never grant access to a file.
import { HIGHLIGHT_SOURCE_MAX_BYTES } from "@ai-sidekicks/contracts/highlight";
import { PAGE_MAX_BYTES } from "@ai-sidekicks/contracts/jsonrpc/page";
import type { ReviewComparison } from "#renderer/store/session/composer-requests.js";
import { readComparison } from "#renderer/services/daemon/session/comparison.js";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import { indexPatch, PatchSource } from "./hunk/bands.js";
import type {
  DiffFile as WireDiffFile,
  GitDiffFrame,
  GitDiffReadRequest,
} from "@ai-sidekicks/contracts/git/local";
import type {
  TranscriptPatchFile,
  TranscriptPatchListResponse,
} from "@ai-sidekicks/contracts/transcript/operations";

import type { FilePathRef, ServedDaemonCall } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import {
  type DaemonReply,
  abandonedReadRefusal,
  unwrapDaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import type { DiffFile, DiffFileChange, DiffModel } from "./model.js";
import { parseFilePatch, unreadablePatch, type ComparedStates } from "./patch-parse.js";

/** A complete catalog projected with bounded inline patches or indexes for the rest. */
export interface IndexedComparison extends Omit<GitDiffFrame, "fileCount" | "commitCount"> {
  readonly files: readonly IndexedFile[];
  readonly commits?: ReviewComparison["commits"];
}

/** Keep the displayed selection alive until a replacement has been indexed successfully. */
export class ComparisonPages {
  #shown: ReviewComparison | undefined;

  public get lost(): AbortSignal | undefined {
    return this.#shown?.lost;
  }

  public release(): void {
    this.#shown?.release();
    this.#shown = undefined;
  }

  public async load(
    bridge: PlatformBridge,
    request: GitDiffReadRequest,
    signal: AbortSignal,
    supplied?: ServedDaemonCall<ReviewComparison>,
    previous?: DiffModel,
  ): Promise<DaemonReply<DiffModel>> {
    const reply = supplied
      ? { ...supplied, status: "served" as const }
      : await readComparison(bridge, request, signal);
    if (reply.status === "refused") return reply;
    const comparison = reply.value;
    comparison.transfer(signal);
    try {
      const files: IndexedFile[] = [];
      const sameCheckout =
        JSON.stringify(previous?.checkout) === JSON.stringify(comparison.checkout);
      const held = new Map(previous?.files.map((file) => [file.path, file]));
      const replacements: (() => void)[] = [];
      let next = 0;
      for (const [index, file] of comparison.files.entries()) {
        const start = next;
        while (comparison.layout[next]?.file === index) next++;
        const length = file.patchBytes;
        if (start === next || !length) {
          files.push(file.additions || file.deletions ? { ...file, indexed: null } : file);
          continue;
        }
        const bands = comparison.layout.slice(start, next);
        const prior = held.get(file.path);
        if (
          prior &&
          sameCheckout &&
          file.oldBlobId === prior.oldBlobId &&
          file.newBlobId === prior.newBlobId &&
          JSON.stringify(prior.change) === JSON.stringify(changeOf(file)) &&
          JSON.stringify(prior.gap) === JSON.stringify(file.gap)
        ) {
          const first = prior.hunks[0];
          const replace = (first?.pages ?? first?.batch)?.source.replacement(
            comparison,
            index,
            bands,
          );
          if (replace) {
            replacements.push(replace);
            files.push({
              ...file,
              ...(prior.gap && { gap: prior.gap }),
              indexed: prior.hunks,
              ...(prior.syntaxHunks && { syntaxHunks: prior.syntaxHunks }),
            });
            continue;
          }
        }
        const source = new PatchSource(comparison, index, bands);
        // Even an empty line needs a two-byte JSON separator (or the outer quotes).
        // Skip reverse reconstruction if either side already exceeds that lower bound.
        const fits =
          length <= PAGE_MAX_BYTES &&
          bands.every(
            ({ oldEnd, newEnd }) =>
              2 * (Math.max(oldEnd, newEnd) - 1) <= HIGHLIGHT_SOURCE_MAX_BYTES,
          );
        files.push({
          ...file,
          indexed: indexPatch(bands, source),
          // A patch includes both sides, prefixes and headers. Bound the optional
          // read by the transport page. The highlighter checks each side separately.
          ...(fits && {
            syntaxHunks: syntaxReader(source, file, length, {
              headRef: comparison.head,
              baseRef: comparison.base,
            }),
          }),
        });
      }
      if (next !== comparison.layout.length || comparison.lost.aborted)
        throw new Error("The comparison layout is unavailable.");
      if (isReadAbandoned(signal)) throw new RefusalError(abandonedReadRefusal());
      const model = diffModelFromRead({ ...comparison, files }, reply.fileRefs, previous);
      for (const replace of replacements) replace();
      this.release();
      if (next || comparison.commits) {
        comparison.transfer();
        this.#shown = comparison;
      } else comparison.release();
      return { status: "served", value: model };
    } catch (error) {
      comparison.release();
      return {
        status: "refused",
        refusal:
          error instanceof RefusalError
            ? error.refusal
            : refuse("review", "git.readFailed", "Couldn't load changes"),
      };
    }
  }
}

/** A comparison refreshed by the window that owns it. */
export function createComparisonRead(
  bridge: PlatformBridge,
  clock: Clock,
  request: GitDiffReadRequest,
  restoredReview?: RestoredReview,
): PushDrivenRead<DiffModel> {
  let previous: DiffModel | undefined;
  const pages = new ComparisonPages();
  return new PushDrivenRead({
    clock,
    origin: "review",
    read: async (signal, reasons) => {
      const saved = reasons.includes("subscribe")
        ? restoredReview?.takeGit?.(bridge.transportReconnect.connection, request)
        : undefined;
      const model = unwrapDaemonReply(await pages.load(bridge, request, signal, saved, previous));
      if (!isReadAbandoned(signal)) previous = model;
      return model;
    },
    // The workflow reader owns reconnect and focus signals.
    subscribe: () => () => pages.release(),
  });
}

/** Name both ends of the indexed comparison exactly as the daemon did. */
export function diffModelFromRead(
  response: IndexedComparison,
  fileRefs?: Readonly<Record<string, FilePathRef>>,
  previous?: DiffModel,
): DiffModel {
  const comparedStates: ComparedStates = { baseRef: response.base, headRef: response.head };
  const held = new Map(previous?.files.map((file) => [file.path, file]));
  const files = response.files.map((wire) => {
    const fileRef = wire.openFile ? fileRefs?.[wire.openFile.path] : undefined;
    const file = held.get(wire.path);
    // A path match only locates the candidate. A new editor offer or gap source
    // must replace its file, even when the displayed text is identical.
    if (
      file &&
      (wire.indexed === file.hunks ||
        (wire.indexed === undefined && !file.hunks[0]?.pages && !file.hunks[0]?.batch)) &&
      file.patch === wire.patch &&
      file.oldBlobId === wire.oldBlobId &&
      file.newBlobId === wire.newBlobId &&
      file.counts?.insertions === wire.additions &&
      file.counts.deletions === wire.deletions &&
      file.newestTurn === wire.newestTurn &&
      file.binary === (wire.binary || undefined) &&
      file.modeChanged === (wire.modeChanged || undefined) &&
      file.unreadable === wire.unreadable &&
      file.stepName === wire.step?.nodeName &&
      JSON.stringify(file.change) === JSON.stringify(changeOf(wire)) &&
      JSON.stringify(file.gap) === JSON.stringify(wire.gap)
    )
      return file.fileRef === fileRef ? file : { ...file, fileRef };
    return { ...diffFileFromWire(wire, comparedStates, file), fileRef };
  });
  const model: DiffModel = {
    ...comparedStates,
    comparisonTag: response.comparisonTag,
    checkout: response.checkout,
    headCommitId: response.headCommitId,
    requestUrl: response.requestUrl,
    requestBaseCommitId: response.requestBaseCommitId,
    baseCommitId: response.baseCommitId,
    commits: response.commits,
    files,
  };
  if (
    previous &&
    previous.files.length === files.length &&
    files.every((file, index) => file === previous.files[index]) &&
    previous.baseRef === model.baseRef &&
    previous.headRef === model.headRef &&
    previous.headCommitId === model.headCommitId &&
    previous.baseCommitId === model.baseCommitId &&
    previous.requestUrl === model.requestUrl &&
    previous.requestBaseCommitId === model.requestBaseCommitId &&
    previous.comparisonTag === model.comparisonTag &&
    JSON.stringify(previous.checkout) === JSON.stringify(model.checkout) &&
    previous.commits === model.commits
  )
    return previous;
  return model;
}

/**
 * The model a tool call's left-out patches draw, from the `transcript.patch.list` pages read from
 * the call's first file on, in order. A page the one before ended inside a file (its `next` offset
 * past zero) opens with the rest of that file's patch or raw text, or reports it damaged.
 */
export function diffModelFromPatchList(
  pages: readonly TranscriptPatchListResponse[],
  comparedStates: ComparedStates,
): DiffModel {
  return {
    ...comparedStates,
    files: joinedPatchFiles(pages).map((file) => diffFileFromPatchFile(file, comparedStates)),
  };
}

type IndexedFile = WireDiffFile &
  Pick<DiffFile, "syntaxHunks"> & {
    readonly patch?: string;
    readonly indexed?: DiffFile["hunks"] | null;
  };

function syntaxReader(
  source: PatchSource,
  file: WireDiffFile,
  length: number,
  compared: ComparedStates,
): NonNullable<DiffFile["syntaxHunks"]> {
  return async (signal) => {
    try {
      const bytes = await source.read(0, length, signal);
      const parts = parseFilePatch(
        new TextDecoder("utf-8", { ignoreBOM: true }).decode(bytes),
        compared,
      );
      if (parts)
        return contextRanges(
          file,
          parts.flatMap((part) => part.hunks),
        ).hunks;
    } catch {
      return;
    }
  };
}

function diffFileFromWire(
  file: IndexedFile,
  comparedStates: ComparedStates,
  previous?: DiffFile,
): DiffFile {
  // Git can represent a change of type with two patches in one wire file.
  const parsed = file.patch ? parseFilePatch(file.patch, comparedStates) : [];
  return {
    path: file.path,
    change: changeOf(file),
    newestTurn: file.newestTurn,
    oldBlobId: file.oldBlobId,
    newBlobId: file.newBlobId,
    counts: { insertions: file.additions, deletions: file.deletions },
    ...(file.modeChanged === true ? { modeChanged: true } : {}),
    ...(file.binary === true ? { binary: true } : {}),
    ...(file.unreadable === undefined ? {} : { unreadable: file.unreadable }),
    ...(file.step === undefined ? {} : { stepName: file.step.nodeName }),
    ...(file.patch === undefined ? {} : { patch: file.patch }),
    ...(file.syntaxHunks && { syntaxHunks: file.syntaxHunks }),
    ...(file.indexed === null
      ? { hunks: [], patchUnavailable: { reason: "damaged" as const } }
      : file.indexed !== undefined
        ? previous && file.indexed === previous.hunks
          ? {
              hunks: previous.hunks,
              ...(previous.gap && { gap: previous.gap }),
              ...(previous.tail && { tail: previous.tail }),
            }
          : contextRanges(file, file.indexed)
        : parsed === undefined
          ? unreadablePatch(file.patch ?? "")
          : contextRanges(
              file,
              parsed.flatMap((part) => part.hunks),
            )),
  };
}

/** A deletion can have no head line, and an insertion no base line. Advance only the
 * sides a hunk actually holds. Provider text alone never authorizes a disk read. */
function contextRanges(
  file: WireDiffFile,
  hunks: DiffFile["hunks"],
): Pick<DiffFile, "hunks" | "gap" | "tail"> {
  if (!file.gap || !hunks.length) return { hunks };
  let base = 1;
  let head = 1;
  const indexed = hunks.map((hunk) => {
    const first = hunk.lines[0];
    const count =
      hunk.batch && !hunk.pages
        ? hunk.batch.band.newStart - head
        : hunk.pages
          ? hunk.pages.range.newStart - head
          : first?.headLineNumber !== undefined
            ? first.headLineNumber - head
            : (first?.baseLineNumber ?? base) - base;
    const gap = { base, head, count };
    head += count;
    base += count;
    if (hunk.batch && !hunk.pages) {
      head = hunk.batch.band.newEnd;
      base = hunk.batch.band.oldEnd;
    } else if (hunk.pages) {
      head += hunk.pages.range.newLines;
      base += hunk.pages.range.oldLines;
    }
    for (const line of hunk.lines) {
      if (line.headLineNumber !== undefined) head += 1;
      if (line.baseLineNumber !== undefined) base += 1;
    }
    return count > 0 ? { ...hunk, gap } : hunk;
  });
  return { gap: file.gap, hunks: indexed, tail: { base, head } };
}

/** The wire file's kind, with the path a rename came from, which the wire sends exactly then. */
function changeOf(file: WireDiffFile): DiffFileChange {
  return file.kind === "renamed"
    ? { kind: "renamed", renamedFrom: file.oldPath }
    : { kind: file.kind };
}

/** Each file of the pages once, its pieces split across a page end joined in order. */
function joinedPatchFiles(pages: readonly TranscriptPatchListResponse[]): TranscriptPatchFile[] {
  const files: TranscriptPatchFile[] = [];
  let opensInsideFile = false;
  for (const page of pages) {
    page.files.forEach((file, fileIndex) => {
      const continued = files.at(-1);
      if (fileIndex === 0 && opensInsideFile && continued !== undefined) {
        files[files.length - 1] = withRestOf(continued, file);
      } else {
        files.push(file);
      }
    });
    opensInsideFile = page.next !== null && page.next.offset > 0;
  }
  return files;
}

/** One file's text so far followed by the piece the next page carries. */
function withRestOf(file: TranscriptPatchFile, rest: TranscriptPatchFile): TranscriptPatchFile {
  if (file.unavailable === undefined && rest.unavailable === undefined) {
    return { ...file, patch: file.patch + rest.patch };
  }
  if (file.unavailable === "unreadable" && rest.unavailable === "unreadable") {
    return { ...file, rawPatch: file.rawPatch + rest.rawPatch };
  }
  // The store can report damage on a later read. Never display or copy a partial file.
  return {
    path: file.path,
    ...(file.oldPath !== undefined && { oldPath: file.oldPath }),
    unavailable: "damaged",
  };
}

/**
 * One left-out patch as the model draws it. A moved file is named by its new path and its change
 * by its old one; an empty patch has no lines and nothing to copy.
 */
function diffFileFromPatchFile(
  file: TranscriptPatchFile,
  comparedStates: ComparedStates,
): DiffFile {
  const moved: DiffFileChange | undefined =
    file.oldPath === undefined ? undefined : { kind: "renamed", renamedFrom: file.oldPath };
  if (file.unavailable === undefined) {
    const parts = file.patch === "" ? [] : parseFilePatch(file.patch, comparedStates);
    if (!parts || parts.length > 1) {
      return {
        path: file.path,
        change: moved ?? { kind: "modified" },
        ...unreadablePatch(file.patch),
      };
    }
    const parsed = parts[0];
    return {
      path: file.path,
      change: moved ?? parsed?.change ?? { kind: "modified" },
      counts: { insertions: file.additions, deletions: file.deletions },
      ...(parsed?.modeChanged === true ? { modeChanged: true } : {}),
      ...(parsed?.binary === true ? { binary: true } : {}),
      ...(file.patch === "" ? {} : { patch: file.patch }),
      hunks: parsed?.hunks ?? [],
    };
  }
  return {
    path: file.path,
    change: moved ?? { kind: "modified" },
    patchUnavailable:
      file.unavailable === "unreadable"
        ? { reason: "unreadable", rawPatch: file.rawPatch }
        : { reason: file.unavailable },
    hunks: [],
  };
}
