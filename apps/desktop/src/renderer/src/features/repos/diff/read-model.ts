// Review indexes a pinned Git comparison. Tool patches still arrive as whole text
// or raw fallback and never grant access to a file.
import type { ReviewComparison } from "#renderer/store/review-comparison.js";
import {
  comparisonReadFailure,
  readComparison,
} from "#renderer/services/daemon/session/comparison.js";
import { sameCheckout } from "#renderer/services/daemon/session/workspace.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { groupStart } from "./catalog.js";
import { PatchSource } from "./hunk/source.js";
import { contextRanges, patchSource } from "./hunk/bands.js";
import { indexDirectory } from "./hunk/directory.js";
import {
  DIFF_FILE_GROUP,
  DIFF_BAND_BLOCKS,
  type DiffBand,
  type DiffCatalogFile,
  type DiffFile as WireDiffFile,
  type GitDiffFrame,
  type GitDiffReadRequest,
} from "@ai-sidekicks/contracts/git/local";
import type {
  TranscriptPatchFile,
  TranscriptPatchListResponse,
} from "@ai-sidekicks/contracts/transcript/operations";

import type { ServedDaemonCall } from "#shared/preload-api.js";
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
import { FileCatalog, type DiffFile, type DiffFileChange, type DiffModel } from "./model.js";
import { parseFilePatch, unreadablePatch, type ComparedStates } from "./patch-parse.js";

/** The file records chosen for projection, with the selected comparison's own labels. */
export interface IndexedComparison extends Omit<
  GitDiffFrame,
  "fileCount" | "commitCount" | "bandCount" | "additions" | "deletions"
> {
  readonly totals?: NonNullable<DiffModel["totals"]>;
  readonly files: readonly IndexedFile[];
  readonly commits?: ReviewComparison["commits"];
}

export type ComparisonRestore = DaemonReply<DiffModel> | { readonly status: "changed" };

/** Keep the displayed selection alive until a replacement has been indexed successfully. */
export class ComparisonPages {
  #shown: FileCatalog | undefined;

  public get lost(): AbortSignal | undefined {
    return this.#shown?.comparison.lost;
  }

  public release(): void {
    this.#shown?.release();
    this.#shown = undefined;
  }

  /** A reconnect may renew page grants only for the comparison already on screen. */
  public async restore(
    bridge: PlatformBridge,
    request: GitDiffReadRequest,
    signal: AbortSignal,
    previous: DiffModel,
  ): Promise<ComparisonRestore> {
    const reply = await readComparison(bridge, request, signal);
    if (reply.status === "refused") return reply;
    const shown = previous.catalog?.comparison;
    const next = reply.value;
    // Note and gap grants expire with the service. The ordered digest covers the full patch,
    // including working files outside the visible window that can change without moving HEAD.
    if (
      !shown?.checkout ||
      !next.checkout ||
      !sameCheckout(shown.checkout, next.checkout) ||
      shown.contentDigest === undefined ||
      shown.contentDigest !== next.contentDigest ||
      shown.head !== next.head ||
      shown.base !== next.base ||
      shown.headCommitId !== next.headCommitId ||
      shown.baseCommitId !== next.baseCommitId ||
      shown.reviewBranch?.name !== next.reviewBranch?.name ||
      shown.reviewBranch?.repository !== next.reviewBranch?.repository ||
      shown.requestUrl !== next.requestUrl ||
      shown.requestBaseCommitId !== next.requestBaseCommitId
    ) {
      next.release();
      return { status: "changed" };
    }
    return this.load(bridge, request, signal, reply, previous, previous.catalog?.opening);
  }

  public async load(
    bridge: PlatformBridge,
    request: GitDiffReadRequest,
    signal: AbortSignal,
    supplied?: ServedDaemonCall<ReviewComparison>,
    previous?: DiffModel,
    openingPath?: string,
    retainAnchor = true,
    checked?: number,
  ): Promise<DaemonReply<DiffModel>> {
    const reply = supplied
      ? { ...supplied, status: "served" as const }
      : await readComparison(bridge, request, signal);
    if (reply.status === "refused") return reply;
    const comparison = reply.value;
    comparison.transfer(signal);
    const catalog = new FileCatalog(comparison, bridge);
    try {
      // Workflow comparisons have no checkout on either side of a refresh.
      const prior =
        previous?.checkout === comparison.checkout ||
        (previous?.checkout &&
          comparison.checkout &&
          sameCheckout(previous.checkout, comparison.checkout))
          ? previous
          : undefined;
      const opening =
        openingPath && catalog.count ? await catalog.find(openingPath, signal, checked) : undefined;
      if (openingPath && opening !== undefined) catalog.opening = openingPath;
      let model: DiffModel;
      // A scroll can cross several file groups during a refresh. Recheck
      // both the anchor and its neighbors before transferring any grants.
      for (;;) {
        const displayed = prior?.catalog;
        const resident = displayed?.current ?? prior;
        const anchor = retainAnchor ? displayed?.anchor : undefined;
        const range = displayed?.viewport;
        const position =
          anchor && anchor !== openingPath && catalog.count
            ? await catalog.find(anchor, signal)
            : undefined;
        const center = position ?? opening ?? 0;
        const radius = anchor && range ? range.last - range.first + 1 : 0;
        const first = groupStart(Math.max(0, center - radius));
        const end = groupStart(center + radius) + DIFF_FILE_GROUP;
        const replacements: (() => void)[] = [];
        model = await projectFiles(catalog, first, end, signal, resident, replacements);
        signal.throwIfAborted();
        if (
          retainAnchor &&
          (displayed?.anchor !== anchor ||
            (displayed?.current !== resident && displayed !== undefined) ||
            displayed?.viewport !== range)
        )
          continue;
        for (const replace of replacements) replace();
        break;
      }
      catalog.current = model;
      this.release();
      if (comparison.fileCount || comparison.commits) {
        comparison.transfer();
        this.#shown = catalog;
      } else catalog.release();
      return { status: "served", value: model };
    } catch (error) {
      catalog.release();
      return {
        status: "refused",
        refusal: comparisonReadFailure(error),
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
  previous?: DiffModel,
  replacements?: (() => void)[],
): DiffModel {
  const comparedStates: ComparedStates = { baseRef: response.base, headRef: response.head };
  const held = new Map(previous?.files.map((file) => [file.path, file]));
  const files = response.files.map((wire) => {
    const file = held.get(wire.path);
    // A path match only locates the candidate. Preserve mounted windows and
    // editor actions only when the file and its gap source are unchanged.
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
      file.picture === (wire.picture || undefined) &&
      file.binary === (wire.binary || undefined) &&
      file.modeChanged === (wire.modeChanged || undefined) &&
      file.unreadable === wire.unreadable &&
      file.stepName === wire.step?.nodeName &&
      JSON.stringify(file.change) === JSON.stringify(changeOf(wire)) &&
      JSON.stringify(file.gap) === JSON.stringify(wire.gap)
    ) {
      const held = file.editor;
      const next = wire.editor;
      if (held === next) return file;
      if (held && next && replacements) {
        replacements.push(() => {
          held.read = next.read;
        });
        return file;
      }
      return { ...file, editor: next };
    }
    return { ...diffFileFromWire(wire, comparedStates, file), editor: wire.editor };
  });
  const model: DiffModel = {
    ...comparedStates,
    comparisonTag: response.comparisonTag,
    checkout: response.checkout,
    headCommitId: response.headCommitId,
    reviewBranch: response.reviewBranch,
    requestUrl: response.requestUrl,
    requestBaseCommitId: response.requestBaseCommitId,
    baseCommitId: response.baseCommitId,
    commits: response.commits,
    ...(response.totals && { totals: response.totals }),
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
    previous.reviewBranch?.name === model.reviewBranch?.name &&
    previous.reviewBranch?.repository === model.reviewBranch?.repository &&
    previous.requestUrl === model.requestUrl &&
    previous.requestBaseCommitId === model.requestBaseCommitId &&
    previous.comparisonTag === model.comparisonTag &&
    previous.commits === model.commits &&
    previous.totals?.insertions === model.totals?.insertions &&
    previous.totals?.deletions === model.totals?.deletions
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

/** Project only the current file window. Identity and editor grants change together. */
export async function projectFiles(
  catalog: FileCatalog,
  first: number,
  until: number,
  signal: AbortSignal,
  prior?: DiffModel,
  replacements: (() => void)[] = [],
): Promise<DiffModel> {
  const { comparison } = catalog;
  const held = new Map(prior?.files.map((file) => [file.path, file]));
  const files: IndexedFile[] = [];
  let layout: readonly DiffBand[] = [];
  let start = 0;
  let next: number | undefined;
  const end = Math.min(until, catalog.count);
  for (let page = groupStart(first); page < end; page += DIFF_FILE_GROUP) {
    const group = await catalog.group(page, signal);
    for (const entry of group.slice(Math.max(first - page, 0), end - page)) {
      if (next !== undefined && entry.firstBand !== next)
        throw new Error("The file layout is incomplete.");
      next = entry.firstBand + entry.bandCount;
      const index = first + files.length;
      const existing = held.get(entry.file.path);
      if (existing && prior?.catalog === catalog) {
        files.push({
          ...entry.file,
          picture: entry.picture,
          editor: existing.editor,
          indexed: existing.hunks,
        });
        continue;
      }
      const bands: DiffBand[] = [];
      // The endpoints locate a large file and its tail. The body stays on the
      // selection until someone unfolds the file or follows a link into it.
      const stride = entry.bandCount > DIFF_BAND_BLOCKS ? entry.bandCount - 1 : 1;
      for (let ordinal = entry.firstBand; ordinal < next; ordinal += stride) {
        if (ordinal >= start + layout.length) {
          start = ordinal;
          layout = await comparison.layout(ordinal, signal);
        }
        const band = layout[ordinal - start];
        if (band?.file !== index) throw new Error("The file layout has changed.");
        bands.push(band);
      }
      files.push(indexFile(comparison, index, entry, bands, existing, replacements));
    }
  }
  if (files.length !== end - first || comparison.lost.aborted)
    throw new Error("The comparison layout is unavailable.");
  if (isReadAbandoned(signal)) throw new RefusalError(abandonedReadRefusal());
  const totals = { insertions: comparison.additions, deletions: comparison.deletions };
  const model = diffModelFromRead({ ...comparison, files, totals }, prior, replacements);
  return { ...model, catalog, firstFile: first };
}

/** List rows and off-screen notes use the same change and count projection without any hunks. */
export function catalogFile(file: WireDiffFile, picture?: boolean): DiffFile {
  return {
    ...(picture && { picture: true }),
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
    hunks: [],
  };
}

type IndexedFile = WireDiffFile & {
  readonly picture?: boolean;
  readonly editor?: DiffFile["editor"];
  readonly patch?: string;
  readonly indexed?: DiffFile["hunks"] | null;
};

/** Rebind unchanged files only after every read needed by the replacement has succeeded. */
function indexFile(
  comparison: ReviewComparison,
  index: number,
  entry: DiffCatalogFile,
  bands: readonly DiffBand[],
  prior: DiffFile | undefined,
  replacements: (() => void)[],
): IndexedFile {
  const file = { ...entry.file, picture: entry.picture };
  const editor = entry.editor
    ? { read: (signal: AbortSignal) => comparison.editor(index, signal) }
    : undefined;
  if (!bands.length || !file.patchBytes)
    return {
      ...file,
      editor,
      ...((file.additions || file.deletions) && { indexed: null }),
    };
  if (
    prior &&
    file.oldBlobId === prior.oldBlobId &&
    file.newBlobId === prior.newBlobId &&
    JSON.stringify(prior.change) === JSON.stringify(changeOf(file)) &&
    JSON.stringify(prior.gap) === JSON.stringify(file.gap)
  ) {
    const replace = patchSource(prior.hunks)?.replacement(comparison, index, entry, bands);
    if (replace) {
      replacements.push(replace);
      return { ...file, editor, ...(prior.gap && { gap: prior.gap }), indexed: prior.hunks };
    }
  }
  const source = new PatchSource(comparison, index, entry, bands);
  return { ...file, editor, indexed: indexDirectory(bands, source, entry.bandCount) };
}

function diffFileFromWire(
  file: IndexedFile,
  comparedStates: ComparedStates,
  previous?: DiffFile,
): DiffFile {
  // Git can represent a change of type with two patches in one wire file.
  const parsed = file.patch ? parseFilePatch(file.patch, comparedStates) : [];
  return {
    ...catalogFile(file, file.picture),
    ...(file.patch === undefined ? {} : { patch: file.patch }),
    ...(file.indexed === null
      ? { hunks: [], patchUnavailable: { reason: "damaged" as const } }
      : file.indexed !== undefined
        ? previous && file.indexed === previous.hunks
          ? {
              hunks: previous.hunks,
              ...(previous.gap && { gap: previous.gap }),
              ...(previous.tail && { tail: previous.tail }),
            }
          : withContext(file, file.indexed)
        : parsed === undefined
          ? unreadablePatch(file.patch ?? "")
          : withContext(
              file,
              parsed.flatMap((part) => part.hunks),
            )),
  };
}

function withContext(
  file: WireDiffFile,
  hunks: DiffFile["hunks"],
): Pick<DiffFile, "hunks" | "gap" | "tail"> {
  return file.gap && hunks.length ? { gap: file.gap, ...contextRanges(hunks, true) } : { hunks };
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
