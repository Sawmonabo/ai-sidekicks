import { useEffect, useState } from "react";
import type { GitDiffReadResponse } from "@ai-sidekicks/contracts/git/local";
import type { WorkingTreeChange } from "@ai-sidekicks/contracts/repo/git-reads";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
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
): Reading & {
  readonly isCurrent: boolean;
  readonly filePath: string | undefined;
  readonly target: ReviewLine | undefined;
  readonly showNotes: boolean;
  readonly select: (comparison: CheckoutComparison, target?: ReviewLine) => void;
  readonly openNote: (note: ReviewNote) => void;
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
      if (destination === "notes") return;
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
        setSelection((previous) => ({
          comparison: { sessionId, scope: "changes" },
          revision: (previous?.revision ?? 0) + 1,
          ...("path" in destination
            ? {
                filePath: destination.path,
                ...(destination.line === undefined
                  ? {}
                  : {
                      target: {
                        path: destination.path,
                        side: "added" as const,
                        line: destination.line,
                      },
                    }),
              }
            : { supplied: { status: "served" as const, ...destination } }),
        }));
      }
    }
    receive();
    setSelection(
      (previous) => previous ?? { comparison: { sessionId, scope: "changes" }, revision: 0 },
    );
    return requests.onReview(receive);
  }, [requests, sessionId]);
  function select(comparison: CheckoutComparison, target?: ReviewLine): void {
    setShowNotes(false);
    setSelection((previous) => {
      const changed = selectedCommit(previous?.comparison) !== selectedCommit(comparison);
      return {
        comparison,
        revision: (previous?.revision ?? 0) + (changed ? 1 : 0),
        ...(target === undefined ? {} : { target }),
      };
    });
  }
  // Switching commits and reloading keep the old patch and its own anchors until success.
  const { value }: { value: Reading } = useSubjectRead<DaemonReply<GitDiffReadResponse>, Reading>(
    session,
    selection && JSON.stringify(selectAllCommits(selection.comparison)),
    (_key, signal) => {
      if (!selection) return undefined;
      if (selection.supplied) return Promise.resolve(selection.supplied);
      return callDaemon(bridge, "git.diff.read", selection.comparison, { signal });
    },
    {
      unsettled: () => ({ state: { kind: "not-loaded" } }),
      settled: (reply) => {
        if (reply.status === "refused") {
          return value.state.kind === "loaded"
            ? { ...value, refreshFailed: true }
            : { state: { kind: "failed", refusal: reply.refusal } };
        }
        return {
          state: { kind: "loaded", value: diffModelFromRead(reply.value, reply.fileRefs) },
          comparison: selection?.comparison,
          revision: selection?.revision,
          change,
        };
      },
    },
    selection?.revision,
  );
  // A note opened directly from the composer has no loaded history to consult yet.
  useEffect(() => {
    const anchor = selection?.target?.comparison;
    if (
      !selection ||
      value.revision !== selection.revision ||
      !anchor ||
      !("headCommitId" in anchor) ||
      value.state.kind !== "loaded"
    )
      return;
    const { comparison } = selection;
    if (comparison.scope === "changes" || comparison.commitId !== undefined) return;
    const { commits, baseCommitId, headCommitId, requestUrl } = value.state.value;
    if (requestUrl !== anchor.requestUrl) return;
    if (headCommitId === anchor.headCommitId && baseCommitId === anchor.base) return;
    if (!commits?.some((commit) => commit.commitId === anchor.headCommitId)) return;
    setSelection((previous) =>
      previous === selection
        ? {
            ...selection,
            comparison: { ...comparison, commitId: anchor.headCommitId },
            revision: selection.revision + 1,
          }
        : previous,
    );
  }, [selection, value]);
  const isCurrent = value.state.kind === "loaded" && value.revision === selection?.revision;
  return {
    ...value,
    comparison: value.comparison ?? selection?.comparison,
    isCurrent,
    filePath: isCurrent ? selection?.filePath : undefined,
    target: isCurrent ? selection?.target : undefined,
    showNotes,
    select,
    openNotes: () => setShowNotes(true),
    reload: (requestNumber) => {
      setShowNotes(false);
      setSelection(
        (previous) =>
          previous && {
            comparison:
              requestNumber === undefined
                ? selectAllCommits(previous.comparison)
                : { scope: "changeRequest", sessionId, changeRequestNumber: requestNumber },
            revision: previous.revision + 1,
            ...(requestNumber === undefined && previous.filePath
              ? { filePath: previous.filePath, ...(previous.target && { target: previous.target }) }
              : {}),
          },
      );
    },
    openNote: (note) => {
      const { scope, base, requestNumber } = note.comparison;
      if (scope === "changeRequest" && requestNumber !== undefined) {
        select({ scope, sessionId, changeRequestNumber: requestNumber }, note);
      } else if (scope === "branch") {
        select({ scope, sessionId, base }, note);
      } else {
        select({ scope: "changes", sessionId }, note);
      }
    },
  };
}

interface Selection {
  readonly comparison: CheckoutComparison;
  readonly filePath?: string;
  readonly supplied?: DaemonReply<GitDiffReadResponse>;
  readonly target?: ReviewLine;
  readonly revision: number;
}

interface Reading {
  readonly state: PushDrivenReadState<DiffModel>;
  readonly comparison?: CheckoutComparison | undefined;
  readonly revision?: number | undefined;
  readonly change?: WorkingTreeChange | undefined;
  readonly refreshFailed?: boolean;
}

function selectedCommit(comparison: CheckoutComparison | undefined): string | undefined {
  return comparison && "commitId" in comparison ? comparison.commitId : undefined;
}
