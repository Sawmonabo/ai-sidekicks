import { useEffect, useState } from "react";
import type { GitDiffReadResponse } from "@ai-sidekicks/contracts/git/local";
import type { WorkingTreeChange } from "@ai-sidekicks/contracts/repo/git-reads";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { DiffModel } from "../model.js";
import { diffModelFromRead } from "../read-model.js";
import type { CheckoutComparison, ReviewLine, ReviewSession } from "../review.js";

/** Changing a host status or focus never replaces the comparison. A manual reread keeps it drawn. */
export function useCheckoutDiff(
  review: ReviewSession,
  change: WorkingTreeChange | undefined,
): Reading & {
  readonly selection: Selection | undefined;
  readonly showNotes: boolean;
  readonly select: (comparison: CheckoutComparison, target?: ReviewLine) => void;
  readonly openNote: (note: ReviewNote) => void;
  readonly openNotes: () => void;
  readonly reload: () => void;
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
      if ("requestNumber" in destination) {
        setSelection({
          comparison: {
            sessionId,
            scope: "changeRequest",
            changeRequestNumber: destination.requestNumber,
          },
          revision: 0,
        });
      } else {
        setSelection((previous) => ({
          comparison: { sessionId, scope: "changes" },
          revision: (previous?.revision ?? 0) + 1,
          supplied: { status: "served", ...destination },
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
    setSelection((previous) => ({
      comparison,
      revision: previous?.revision ?? 0,
      ...(target === undefined ? {} : { target }),
    }));
  }
  const { value }: { value: Reading } = useSubjectRead<DaemonReply<GitDiffReadResponse>, Reading>(
    session,
    JSON.stringify(selection?.comparison),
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
          change,
        };
      },
    },
    selection?.revision,
  );
  // A note opened directly from the composer has no loaded history to consult yet.
  useEffect(() => {
    const anchor = selection?.target?.comparison;
    if (!selection || !anchor || !("headCommitId" in anchor) || value.state.kind !== "loaded")
      return;
    const { comparison } = selection;
    if (comparison.scope === "changes" || comparison.commitId !== undefined) return;
    const { commits, baseCommitId } = value.state.value;
    if (commits?.[0]?.commitId === anchor.headCommitId && baseCommitId === anchor.base) return;
    if (!commits?.some((commit) => commit.commitId === anchor.headCommitId)) return;
    setSelection((previous) =>
      previous === selection
        ? { ...selection, comparison: { ...comparison, commitId: anchor.headCommitId } }
        : previous,
    );
  }, [selection, value]);
  return {
    ...value,
    selection,
    showNotes,
    select,
    openNotes: () => setShowNotes(true),
    reload: () =>
      setSelection(
        (previous) =>
          previous && {
            comparison: previous.comparison,
            revision: previous.revision + 1,
          },
      ),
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
  readonly supplied?: DaemonReply<GitDiffReadResponse>;
  readonly target?: ReviewLine;
  readonly revision: number;
}

interface Reading {
  readonly state: PushDrivenReadState<DiffModel>;
  readonly change?: WorkingTreeChange | undefined;
  readonly refreshFailed?: boolean;
}
