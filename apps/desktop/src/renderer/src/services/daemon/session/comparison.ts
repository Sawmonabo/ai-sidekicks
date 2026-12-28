// One immutable selection for the entire Review. The opening read owns cancellation until
// a store or mounted pane takes the result. Pages can never re-open a different selection.

import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  GitDiffFrame,
  GitDiffReadRequest,
  GitDiffWindow,
  WorkflowRunSnapshotPoint,
} from "@ai-sidekicks/contracts/git/local";
import { PAGE_MAX_BYTES } from "@ai-sidekicks/contracts/jsonrpc/page";
import { pictureCacheByteCap } from "#renderer/lib/picture-cache-cap.js";
import { PROJECT_FILE_GAP_PIECE_BYTES } from "@ai-sidekicks/contracts/repo/git-reads";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import { requestUnsendable } from "#shared/daemon/forwarding.js";
import { DIFF_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { RefusalError, refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import type {
  ReviewComparison,
  ReviewCommit,
  ReviewCommits,
} from "#renderer/store/session/composer-requests.js";
import { artifactTextBoundary } from "../../artifacts/payload-read.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { openObservedSubscription } from "../../transport/observed-subscription.js";
import {
  abandonedReadRefusal,
  callDaemon,
  CALL_REJECTED_FALLBACK,
  type DaemonReply,
  unwrapDaemonReply,
} from "../reply.js";

/** Keep a page's refusal intact. A malformed or incomplete page fails the read. */
export function comparisonReadFailure(error?: unknown): Refusal {
  return error instanceof RefusalError
    ? error.refusal
    : refuse("review", "git.readFailed", "Couldn't load changes");
}

/** The same host and repository must supply the diff and all its subsequent pages. */
export function requestComparison(
  sessionId: SessionId,
  request: Pick<ChangeRequestIdentity, "url" | "number">,
): Extract<GitDiffReadRequest, { scope: "changeRequest" }> {
  return {
    scope: "changeRequest",
    sessionId,
    changeRequestNumber: request.number,
    requestUrl: request.url,
  };
}

/** Stable identity across menu presses, restored addresses and refreshes of the same request. */
export function comparisonRequestKey(request: GitDiffReadRequest): string {
  const { scope, sessionId } = request;
  if (scope === "workflowRun") {
    const point = (at: WorkflowRunSnapshotPoint) => [
      at.point,
      at.epoch,
      at.point === "pause" ? at.pauseNumber : undefined,
    ];
    return JSON.stringify([
      scope,
      sessionId,
      request.workflowRunId,
      point(request.from),
      point(request.to),
    ]);
  }
  if (scope === "changes") {
    return JSON.stringify([
      scope,
      sessionId,
      request.checkout?.workspaceId,
      request.checkout?.version,
    ]);
  }
  return JSON.stringify([
    scope,
    sessionId,
    scope === "branch" ? request.base : request.changeRequestNumber,
    scope === "changeRequest" ? request.requestUrl : undefined,
    request.commitId,
    request.range?.baseCommitId,
    request.range?.headCommitId,
    request.range?.requestUrl,
  ]);
}

/** Hold the same catalog through each page and every transfer to a new reader. */
export async function readComparison(
  bridge: PlatformBridge,
  request: GitDiffReadRequest,
  signal: AbortSignal,
): Promise<DaemonReply<ReviewComparison>> {
  const opened = Promise.withResolvers<DaemonReply<GitDiffFrame>>();
  const lifetime = new ReadScope();
  const editor = new ReadScope();
  const loss = new ReadScope();
  const lost = loss.openRound().signal;
  const connection = bridge.transportReconnect.connection;
  const active = lifetime.openRound().signal;
  let subscriptionId: SubscriptionId | undefined;
  let stop: Unsubscribe | undefined;
  let owner: AbortSignal | undefined;
  function release(): void {
    if (active.aborted) return;
    owner?.removeEventListener("abort", release);
    owner = undefined;
    editor.abandon();
    lifetime.abandon();
    opened.resolve({ status: "refused", refusal: abandonedReadRefusal() });
    stop?.();
    stop = undefined;
  }
  function transfer(next?: AbortSignal): void {
    if (connection !== bridge.transportReconnect.connection) invalidate();
    owner?.removeEventListener("abort", release);
    if (active.aborted) return;
    owner = next;
    if (owner?.aborted) release();
    else owner?.addEventListener("abort", release, { once: true });
  }
  function invalidate(): void {
    if (active.aborted) return;
    loss.abandon();
    release();
  }
  async function page(window: GitDiffWindow, reader: AbortSignal) {
    if (connection !== bridge.transportReconnect.connection) invalidate();
    if (active.aborted || !subscriptionId) throw new RefusalError(abandonedReadRefusal());
    const reply = await callDaemon(
      bridge,
      "git.diff.page",
      {
        sessionId: request.sessionId,
        subscriptionId,
        window,
      },
      { signal: AbortSignal.any([reader, active]) },
    );
    if (
      connection !== bridge.transportReconnect.connection ||
      (reply.status === "refused" && window.kind !== "picture" && !reader.aborted)
    )
      invalidate();
    const value = unwrapDaemonReply(reply);
    if (active.aborted || reader.aborted) throw new RefusalError(abandonedReadRefusal());
    return { value, fileRefs: reply.status === "served" ? reply.fileRefs : undefined };
  }
  // A file can change between comparison and quick look. A refused picture
  // leaves the rest of that selection and its note and editor actions intact.
  const picture: ReviewComparison["picture"] = async (file, change, reader) => {
    let remaining = pictureCacheByteCap(bridge.app.physicalMemoryBytes);
    async function side(before: boolean): Promise<Uint8Array> {
      let bytes: Uint8Array | undefined;
      let offset = 0;
      let cost: number | undefined;
      do {
        const { value } = await page(
          { kind: "picture", file, before, offset, budget: remaining },
          reader,
        );
        if (value.kind === "pictureTooLarge")
          throw new RefusalError(
            refuse("review", "git.readFailed", "This picture is too large to preview."),
          );
        if (
          value.kind !== "picture" ||
          value.size > value.cost ||
          value.cost > remaining ||
          (cost !== undefined && cost !== value.cost) ||
          (bytes && value.size !== bytes.length) ||
          value.data.length !== Math.min(value.size - offset, PAGE_MAX_BYTES)
        )
          throw new Error("The picture was incomplete.");
        cost = value.cost;
        bytes ??= new Uint8Array(value.size);
        bytes.set(value.data, offset);
        offset += value.data.length;
      } while (offset < bytes.length);
      remaining -= cost;
      return bytes;
    }
    try {
      const before = change === "added" ? undefined : await side(true);
      if (change === "deleted" && before) return { status: "served", value: { bytes: before } };
      return { status: "served", value: { bytes: await side(false), before } };
    } catch (error) {
      return { status: "refused", refusal: comparisonReadFailure(error) };
    }
  };
  // Include the three possible continuation bytes of the last UTF-8 scalar. Each readable
  // piece starts where the preceding one ended, even when read in the opposite order.
  const subject: ReviewCommits["subject"] = async (commit, piece, entry, reader) => {
    const size = entry.subjectBytes;
    if (!piece || !size) return { text: entry.subject, hasNext: size !== undefined };
    const prefix = new TextEncoder().encode(entry.subject).byteLength;
    const offset = prefix + (piece - 1) * PROJECT_FILE_GAP_PIECE_BYTES;
    const length = Math.min(size - offset, PROJECT_FILE_GAP_PIECE_BYTES + 3);
    const { value } = await page({ kind: "commitSubject", commit, offset, length }, reader);
    if (value.kind !== "commitSubject" || value.data.byteLength !== length)
      throw new Error("The commit subject was incomplete.");
    return subjectPiece(value.data, size - offset);
  };
  function commitReader(count: number): ReviewCommits {
    return {
      count,
      subject,
      read: async (start, amount, reader) => {
        const end = Math.min(count, start + amount);
        const result: ReviewCommit[] = [];
        while (start + result.length < end) {
          const first = start + result.length;
          const { value } = await page({ kind: "commits", start: first }, reader);
          if (
            value.kind !== "commits" ||
            !value.commits.length ||
            first + value.commits.length > count
          )
            throw new Error("The commit list was incomplete.");
          for (const [index, commit] of value.commits.entries()) {
            if (first + index >= end) break;
            const subjectBytes =
              index === value.commits.length - 1 ? value.subjectBytes : undefined;
            result.push(subjectBytes === undefined ? commit : { ...commit, subjectBytes });
          }
        }
        return result;
      },
    };
  }
  try {
    if (signal.aborted) return { status: "refused", refusal: abandonedReadRefusal() };
    // The bridge can complete synchronously, even before returning its release handle.
    transfer(signal);
    stop = openObservedSubscription(bridge.transportReconnect, () =>
      bridge.daemon.subscribe(
        DIFF_STREAM,
        request,
        (frame) => opened.resolve({ status: "served", value: frame }),
        (end) => {
          opened.resolve({
            status: "refused",
            refusal: normalizeWireRejection(
              "review",
              end.reason === "refused"
                ? end.refusal
                : end.reason === "unsendable"
                  ? requestUnsendable()
                  : new Error("The comparison ended."),
              CALL_REJECTED_FALLBACK,
            ),
          });
          invalidate();
        },
        (id) => {
          subscriptionId = id;
        },
      ),
    );
    if (active.aborted) {
      stop();
      stop = undefined;
    }
    const frame = unwrapDaemonReply(await opened.promise);
    if (!frame.fileCount && (frame.bandCount || frame.additions || frame.deletions))
      throw new Error("The empty comparison has changes.");
    if (connection !== bridge.transportReconnect.connection) invalidate();
    if (active.aborted || !subscriptionId) throw new RefusalError(abandonedReadRefusal());
    return {
      status: "served",
      value: {
        ...frame,
        files: async (start, count, reader) => {
          const { value } = await page({ kind: "files", start, count }, reader);
          if (
            value.kind !== "files" ||
            !value.files.length ||
            value.files.length > count ||
            start + value.files.length > frame.fileCount
          )
            throw new Error("The file list was incomplete.");
          let next = start === 0 ? 0 : undefined;
          for (const entry of value.files) {
            if (next !== undefined && entry.firstBand !== next)
              throw new Error("The file layouts were out of order.");
            next = entry.firstBand + entry.bandCount;
            if (next > frame.bandCount) throw new Error("The file layout was incomplete.");
          }
          if (start + value.files.length === frame.fileCount && next !== frame.bandCount)
            throw new Error("The final file layout was incomplete.");
          return value.files;
        },
        find: async (path, reader) => {
          const { value } = await page({ kind: "find", path }, reader);
          if (value.kind !== "find" || (value.file !== undefined && value.file >= frame.fileCount))
            throw new Error("The changed path could not be checked.");
          return value.file;
        },
        picture,
        editor: async (file, reader) => {
          const press = editor.openRound();
          try {
            const { value, fileRefs } = await page(
              { kind: "editor", file },
              AbortSignal.any([reader, press.signal]),
            );
            if (!press.isCurrent || reader.aborted) return;
            const ref = value.kind === "editor" && fileRefs?.[value.openFile.path];
            if (!ref) throw new Error("The file could not be opened.");
            return ref;
          } catch (error) {
            if (!press.isCurrent && !lost.aborted) return;
            throw error;
          }
        },
        layout: async (start, reader) => {
          const { value } = await page({ kind: "layout", start }, reader);
          if (
            value.kind !== "layout" ||
            !value.bands.length ||
            start + value.bands.length > frame.bandCount
          )
            throw new Error("The comparison layout was incomplete.");
          return value.bands;
        },
        lost,
        ...(frame.commitCount !== undefined && { commits: commitReader(frame.commitCount) }),
        transfer,
        release,
        blocks: async (start, count, reader) => {
          const { value } = await page({ kind: "blocks", start, count }, reader);
          if (value.kind !== "blocks" || value.blocks.length !== count)
            throw new Error("The layout was incomplete.");
          return value.blocks;
        },
        bytes: async (file, offset, length, reader) => {
          const { value } = await page({ kind: "patch", file, offset, length }, reader);
          if (value.kind !== "patch" || value.data.byteLength !== length)
            throw new Error("The patch was incomplete.");
          return value.data;
        },
      },
    };
  } catch (error) {
    release();
    return {
      status: "refused",
      refusal:
        error instanceof RefusalError
          ? error.refusal
          : normalizeWireRejection("review", error, CALL_REJECTED_FALLBACK),
    };
  }
}

function subjectPiece(bytes: Uint8Array, remaining: number) {
  const start = artifactTextBoundary(bytes, 0);
  const end = artifactTextBoundary(bytes, PROJECT_FILE_GAP_PIECE_BYTES);
  const text = new TextDecoder("utf-8", { ignoreBOM: true, fatal: true }).decode(
    bytes.subarray(start, end),
  );
  return { text, hasNext: end < remaining };
}
