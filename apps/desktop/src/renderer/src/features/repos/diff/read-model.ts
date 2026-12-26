// The daemon's two diff reads as the model the views render. Review's read carries each file's
// patch with its facts, so the path, kind, mode, binary, unreadable and step facts are taken from
// the wire file, which states them for a file with no patch too, and only the hunks from its
// parsed patch. A tool call's left-out patches come paged, a file's patch or raw text split where
// a page ends, and each file names a move by its old path and says why it has no patch to draw.

import type {
  DiffFile as WireDiffFile,
  GitDiffReadResponse,
  GitDiffReadRequest,
} from "@ai-sidekicks/contracts/git/local";
import type {
  TranscriptPatchFile,
  TranscriptPatchListResponse,
} from "@ai-sidekicks/contracts/transcript/operations";

import type { FilePathRef } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import type { DiffFile, DiffFileChange, DiffModel } from "./model.js";
import { parseFilePatch, unreadablePatch, type ComparedStates } from "./patch-parse.js";

/** A comparison refreshed by the window that owns it. */
export function createComparisonRead(
  bridge: PlatformBridge,
  clock: Clock,
  request: GitDiffReadRequest,
  restoredReview?: RestoredReview,
): PushDrivenRead<DiffModel> {
  let previous: DiffModel | undefined;
  return new PushDrivenRead({
    clock,
    origin: "review",
    read: async (signal, reasons) => {
      const saved = reasons.includes("subscribe")
        ? restoredReview?.takeGit?.(bridge.transportReconnect.connection, request)
        : undefined;
      const response =
        saved?.value ??
        unwrapDaemonReply(await callDaemon(bridge, "git.diff.read", request, { signal }));
      const model = diffModelFromRead(response, undefined, previous);
      if (!isReadAbandoned(signal)) previous = model;
      return model;
    },
    subscribe: () => () => undefined,
  });
}

/** The model one `git.diff.read` reply draws, its two ends named as the daemon named them. */
export function diffModelFromRead(
  response: GitDiffReadResponse,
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
    return { ...diffFileFromWire(wire, comparedStates), fileRef };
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
    JSON.stringify(previous.commits) === JSON.stringify(model.commits)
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

function diffFileFromWire(file: WireDiffFile, comparedStates: ComparedStates): DiffFile {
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
    ...(parsed === undefined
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
      first?.headLineNumber !== undefined
        ? first.headLineNumber - head
        : (first?.baseLineNumber ?? base) - base;
    const gap = { base, head, count };
    head += count;
    base += count;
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
