import { useEffect, useState } from "react";
import type { GitDiffReadResponse } from "@ai-sidekicks/contracts/git/local";
import type { WorkingTreeChange } from "@ai-sidekicks/contracts/repo/git-reads";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { ReviewFile } from "#renderer/store/session/composer-requests.js";
import type { DiffModel } from "../model.js";
import { diffModelFromRead } from "../read-model.js";
import {
  selectAllCommits,
  type CheckoutComparison,
  type ReviewLine,
  type ReviewSession,
} from "../review.js";

/** Changing a host status or focus never replaces the comparison. A manual reread keeps it drawn. */
export function useCheckoutDiff(
  review: ReviewSession,
  change: WorkingTreeChange | undefined,
  cancelPendingOpen: () => void,
  opening: CheckoutComparison | undefined,
  restoredReview?: RestoredReview,
): Reading & {
  readonly isCurrent: boolean;
  readonly filePath: string | undefined;
  readonly target: ReviewLine | undefined;
  readonly showNotes: boolean;
  readonly select: (comparison: CheckoutComparison, target?: ReviewLine) => void;
  readonly openNote: (note: ReviewNote, branchBase?: string) => void;
  readonly retry: () => void;
  readonly openNotes: () => void;
  readonly reload: (requestNumber?: number) => void;
} {
  const { bridge, session, sessionId } = review;
  const [selection, setSelection] = useState<Selection>();
  const [showNotes, setShowNotes] = useState(false);
  const requests = session.composerRequests;
  useEffect(() => {
    function receive(): void {
      const destination = requests.takeReview();
      if (!destination) return;
      setShowNotes(destination === "notes");
      if (destination === "notes" || destination === "resume") return;
      if (destination === "changes") {
        setSelection((previous) => ({
          comparison: { sessionId, scope: "changes" },
          revision: (previous?.revision ?? 0) + 1,
        }));
      } else if ("requestNumber" in destination) {
        setSelection((previous) => ({
          comparison: {
            sessionId,
            scope: "changeRequest",
            changeRequestNumber: destination.requestNumber,
          },
          revision: (previous?.revision ?? 0) + 1,
        }));
      } else {
        const { checkout, file, ...supplied } = destination;
        setSelection((previous) => ({
          comparison: { sessionId, scope: "changes", ...(checkout && { checkout }) },
          revision: (previous?.revision ?? 0) + 1,
          supplied: { status: "served" as const, ...supplied },
          ...(file && { file: { ...file, visit: (previous?.revision ?? 0) + 1 } }),
          ...(file?.line === undefined
            ? {}
            : { target: { path: file.path, side: "added" as const, line: file.line } }),
        }));
      }
    }
    receive();
    return requests.onReview(receive);
  }, [requests, sessionId]);
  useEffect(() => {
    if (!selection && opening) {
      setSelection((previous) => previous ?? { comparison: opening, revision: 0 });
    }
  }, [selection, opening]);
  function select(comparison: CheckoutComparison, target?: ReviewLine): void {
    cancelPendingOpen();
    setShowNotes(false);
    setSelection((previous) => {
      const changed = selectedCommit(previous?.comparison) !== selectedCommit(comparison);
      return {
        comparison,
        revision: (previous?.revision ?? 0) + (changed ? 1 : 0),
        ...(target && { target: { ...target } }),
      };
    });
  }
  // Switching commits and reloading keep the old patch and its own anchors until success.
  const { value } = useSubjectRead<DaemonReply<GitDiffReadResponse>, Reading>(
    session,
    selection && JSON.stringify(selectAllCommits(selection.comparison)),
    (_key, signal) => {
      if (!selection) return undefined;
      if (selection.supplied) return Promise.resolve(selection.supplied);
      if (selection.revision === 0) {
        const saved = restoredReview?.takeGit?.(
          bridge.transportReconnect.connection,
          selection.comparison,
        );
        if (saved) return Promise.resolve({ status: "served" as const, ...saved });
      }
      return callDaemon(bridge, "git.diff.read", selection.comparison, { signal });
    },
    {
      unsettled: () => ({ state: { kind: "not-loaded" } }),
      settled: (reply): Reading => {
        if (reply.status === "refused") {
          return value.state.kind === "loaded"
            ? { ...value, refreshFailed: reply.refusal }
            : { state: { kind: "failed", refusal: reply.refusal } };
        }
        const model = diffModelFromRead(
          reply.value,
          reply.fileRefs,
          value.state.kind === "loaded" ? value.state.value : undefined,
        );
        // A deletion has no live file. Only a path from this comparison may become
        // the selected file, as a standalone path would trigger a working file read.
        const file = selection?.file;
        const filePath = file?.changeOnly
          ? model.files.find((item) => item.path === file.path)?.path
          : file?.path;
        return {
          // Recheck a standalone working path but retain every unchanged patch and gap.
          state: { kind: "loaded", value: file?.changeOnly === false ? { ...model } : model },
          filePath,
          shownTarget: selection?.target,
          // A refresh may drop a removed patch while the reader has chosen another file.
          // Keep the same visit without opening a missing patch as a standalone file.
          fileVisit: file?.visit,
          comparison: selection?.comparison,
          revision: selection?.revision,
          change,
        };
      },
    },
    selection?.revision,
  );
  const isCurrent = value.state.kind === "loaded" && value.revision === selection?.revision;
  // A note or thread can open against an already loaded comparison. Retain the actual
  // displayed anchor through a reload, even when the original read predated that press.
  const target = isCurrent
    ? selection?.target
    : selection?.refresh
      ? selection.refresh.shownTarget
      : value.shownTarget;
  return {
    ...value,
    comparison: value.comparison ?? selection?.comparison,
    isCurrent,
    filePath: isCurrent && !selection?.file ? undefined : value.filePath,
    fileVisit: isCurrent ? selection?.file?.visit : value.fileVisit,
    target,
    showNotes,
    select,
    openNotes: () => {
      cancelPendingOpen();
      setShowNotes(true);
    },
    retry: () => {
      cancelPendingOpen();
      setSelection((current) => current && { ...current, revision: current.revision + 1 });
    },
    reload: (requestNumber) => {
      cancelPendingOpen();
      setShowNotes(false);
      setSelection(
        (previous) =>
          previous && {
            comparison:
              requestNumber === undefined
                ? selectAllCommits(previous.comparison)
                : { scope: "changeRequest", sessionId, changeRequestNumber: requestNumber },
            revision: previous.revision + 1,
            refresh: { shownTarget: target },
            ...(requestNumber === undefined &&
              selectedCommit(previous.comparison) === undefined && {
                ...(previous.file && { file: previous.file }),
                ...(previous.target && { target: previous.target }),
              }),
          },
      );
    },
    openNote: (note, branchBase) => {
      const anchor = note.comparison;
      const { scope, requestNumber } = anchor;
      if ("headCommitId" in anchor) {
        const range = { baseCommitId: anchor.base, headCommitId: anchor.headCommitId };
        if (scope === "changeRequest" && requestNumber !== undefined && anchor.requestUrl) {
          select(
            {
              scope,
              sessionId,
              changeRequestNumber: requestNumber,
              range: { ...range, requestUrl: anchor.requestUrl },
            },
            note,
          );
        } else if (scope === "branch") {
          select({ scope, sessionId, ...(branchBase && { base: branchBase }), range }, note);
        }
      } else if (scope === "changes") {
        select({ scope, sessionId }, note);
      }
    },
  };
}

interface Selection {
  readonly comparison: CheckoutComparison;
  readonly file?: ReviewFile & { readonly visit: number };
  readonly supplied?: DaemonReply<GitDiffReadResponse>;
  readonly target?: ReviewLine;
  readonly refresh?: { readonly shownTarget: ReviewLine | undefined };
  readonly revision: number;
}

interface Reading {
  readonly state: PushDrivenReadState<DiffModel>;
  readonly filePath?: string | undefined;
  readonly shownTarget?: ReviewLine | undefined;
  readonly fileVisit?: number | undefined;
  readonly comparison?: CheckoutComparison | undefined;
  readonly revision?: number | undefined;
  readonly change?: WorkingTreeChange | undefined;
  readonly refreshFailed?: ExtendedRefusal;
}

function selectedCommit(comparison: CheckoutComparison | undefined): string | undefined {
  if (!comparison || comparison.scope === "changes") return;
  return comparison.commitId ?? JSON.stringify(comparison.range);
}
