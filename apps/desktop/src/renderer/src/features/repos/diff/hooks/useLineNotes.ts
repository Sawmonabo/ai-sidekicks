import { useMemo } from "react";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type {
  ReviewNoteComparison,
  ReviewNoteId,
  SessionReviewNoteAddRequest,
} from "@ai-sidekicks/contracts/review-note";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { workingBlobId, type DiffFile, type DiffModel } from "../model.js";
import type { ReviewAnnotations, ReviewLine } from "../review.js";
import { useReviewAct } from "./useReviewAct.js";

/** Keep the pending draft above the virtual rows, so it survives scrolling off screen. */
export function useLineNotes(diff: DiffModel, review: ReviewAnnotations | undefined): LineEditor {
  const { value: draft, publish: write } = useSubjectScopedState<
    SessionReviewNoteAddRequest | undefined
  >(diff, undefined, () => undefined);
  const act = useReviewAct(diff, "note");
  const { clear, run } = act;
  return useMemo<LineEditor>(
    () => ({
      draft,
      write,
      act,
      begin: (file, line) => {
        if (!review) return;
        const {
          comparison,
          session: { sessionId },
        } = review;
        const base = diff.baseCommitId ?? diff.baseRef;
        let anchor: ReviewNoteComparison;
        if (comparison.scope === "changes") {
          const workingTreeBlobId = workingBlobId(file);
          if (!workingTreeBlobId) return;
          anchor = { scope: comparison.scope, base, workingTreeBlobId };
        } else {
          const headCommitId = comparison.commitId ?? diff.headCommitId;
          if (!headCommitId) return;
          if (comparison.scope === "changeRequest") {
            if (!diff.requestUrl) return;
            anchor = {
              scope: comparison.scope,
              base,
              headCommitId,
              requestNumber: comparison.changeRequestNumber,
              requestUrl: diff.requestUrl,
            };
          } else {
            anchor = { scope: comparison.scope, base, headCommitId };
          }
        }
        clear();
        write({
          sessionId,
          noteId: heldIdAsWireId<ReviewNoteId>(crypto.randomUUID()),
          comparison: anchor,
          path: file.path,
          line: line.line,
          side: line.side,
          body: "",
          ...(file.change.kind === "renamed" ? { oldPath: file.change.renamedFrom } : {}),
        });
      },
      save: () => {
        if (!review || !draft?.body.trim()) return;
        run(
          () => callDaemon(review.session.bridge, "session.reviewNote.add", draft),
          () => write(undefined),
        );
      },
    }),
    [draft, write, act, review, diff, clear, run],
  );
}

interface LineEditor {
  readonly draft: SessionReviewNoteAddRequest | undefined;
  readonly write: (draft: SessionReviewNoteAddRequest | undefined) => void;
  readonly act: ReturnType<typeof useReviewAct>;
  readonly begin: (file: DiffFile, line: ReviewLine) => void;
  readonly save: () => void;
}
