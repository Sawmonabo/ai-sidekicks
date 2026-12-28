import type { PictureRead } from "#renderer/lib/picture.js";
import type { FilePathRef } from "#shared/preload-api.js";
import type {
  DiffBlock,
  DiffBand,
  DiffCommit,
  DiffCatalogFile,
  DiffFile,
  GitDiffFrame,
  GitDiffReadRequest,
} from "@ai-sidekicks/contracts/git/local";

/** The comparisons that belong to the checkout, independent of workflow and cloud snapshots. */
export type CheckoutComparison = Exclude<GitDiffReadRequest, { scope: "workflowRun" }>;

/** A commit's first readable piece. Longer subjects stay with the selected comparison. */
export type ReviewCommit = DiffCommit & { readonly subjectBytes?: number };

/** Random access for the picker, scoped to this comparison's subscription. */
export interface ReviewCommits {
  readonly count: number;
  readonly read: (
    start: number,
    count: number,
    signal: AbortSignal,
  ) => Promise<readonly ReviewCommit[]>;
  readonly subject: (
    index: number,
    piece: number,
    commit: ReviewCommit,
    signal: AbortSignal,
  ) => Promise<{ readonly text: string; readonly hasNext: boolean }>;
}

/** A selected comparison. The opening intent, restore or displayed pane owns it in turn. */
export interface ReviewComparison extends GitDiffFrame {
  /** One page of consecutive files. Advance by the number received. */
  readonly files: (
    start: number,
    count: number,
    signal: AbortSignal,
  ) => Promise<readonly DiffCatalogFile[]>;
  readonly find: (path: string, signal: AbortSignal) => Promise<number | undefined>;
  readonly picture: (
    file: number,
    change: DiffFile["kind"],
    signal: AbortSignal,
  ) => ReturnType<PictureRead>;
  readonly editor: (file: number, signal: AbortSignal) => Promise<FilePathRef | undefined>;
  /** A bounded slice of the global band directory, beginning at this exact ordinal. */
  readonly layout: (start: number, signal: AbortSignal) => Promise<readonly DiffBand[]>;
  readonly blocks: (
    start: number,
    count: number,
    signal: AbortSignal,
  ) => Promise<readonly DiffBlock[]>;
  readonly commits?: ReviewCommits;
  /** The subscription ended unexpectedly. Explicit disposal does not report a loss. */
  readonly lost: AbortSignal;
  readonly bytes: (
    file: number,
    offset: number,
    length: number,
    signal: AbortSignal,
  ) => Promise<Uint8Array>;
  /** Move from the last owner's signal to the next, or to explicit disposal. */
  readonly transfer: (signal?: AbortSignal) => void;
  readonly release: () => void;
}
