import { useState } from "react";
import type { ReviewSubmitVerdict } from "@ai-sidekicks/contracts/git/hosting";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { requestRepository, requestWords } from "#renderer/lib/change-request.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { reviewNoteVersion } from "#renderer/services/daemon/session/review-note.js";
import { useDraftSaveLine } from "#renderer/store/session/hooks/useDraftSaveLine.js";
import { draftKey, submitReview, useHostedDraft } from "../hooks/useHostedDraft.js";
import { useNotesTransfer, useReviewAct } from "../hooks/useReviewAct.js";
import {
  noteLocation,
  submittedReview,
  type SubmittedReview,
  type HostedReview,
  type ReviewSession,
  type ReviewTarget,
} from "../review.js";
import { ReviewResult } from "./ReviewResult.js";
import { HostingLink } from "./HostingLink.js";

const VERDICTS = [
  ["comment", "Comment"],
  ["approve", "Approve"],
  ["requestChanges", "Request changes"],
] as const satisfies readonly (readonly [ReviewSubmitVerdict, string])[];

/** Hand the notes to the composer first. If deletion fails, retry only that step. */
export function SteerWithNotes({
  review,
}: {
  readonly review: ReviewSession;
}): React.JSX.Element | null {
  const { session, bridge, sessionId, isLive } = review;
  const { notes, edits } = review.held;
  const { placed, setPlaced, action } = useNotesTransfer(session);
  const { pending, reading, run } = action;
  const [standing] = useState(reading);
  const save = useDraftSaveLine(session, sessionId);
  const [first, ...rest] = placed ?? notes;
  if (!first && !save.refusal && reading.status !== "refused") return null;
  const reason = edits.size
    ? "Save or cancel note edits first"
    : isLive && placed === undefined
      ? "Send from the chat box while the Sidekick is working"
      : undefined;
  return (
    <div className="meridian-review__line">
      {first && (
        <HoverLabel textRole="description" text={reason}>
          <button
            type="button"
            className="meridian-clickable-word"
            aria-disabled={reason !== undefined}
            disabled={pending}
            onClick={() => {
              if (reason !== undefined) return;
              run<unknown>(
                async () => {
                  if (placed === undefined) {
                    const words = [
                      "Address these review notes:",
                      ...notes.map((note) => `${noteLocation(note)} · ${note.body}`),
                    ].join("\n");
                    const caret = {
                      selectionStart: words.length,
                      selectionEnd: words.length,
                      textLength: words.length,
                    };
                    const refusal = await session.composerRequests.returnToDraft({
                      words,
                      caret,
                      reviewNotes: true,
                      saveFailureOwner: save.owner,
                    });
                    if (refusal) return { status: "refused", refusal } as const;
                    setPlaced(notes);
                  }
                  return callDaemon(bridge, "session.reviewNote.delete", {
                    sessionId,
                    notes: [reviewNoteVersion(first), ...rest.map(reviewNoteVersion)],
                  });
                },
                () => setPlaced(undefined),
              );
            }}
          >
            {placed ? "Clear notes added to the draft" : "Steer the Sidekick"}
          </button>
        </HoverLabel>
      )}
      {save.refusal && (
        <InlineRefusal
          code="draft-save-failed"
          detail={refusedActWords("save draft", save.refusal)}
          attempt={save.refusal}
        />
      )}
      {reading.status === "refused" && (placed || reading.refusal.code === "notes-removed") && (
        <InlineRefusal
          code="review-notes-failed"
          detail={
            placed
              ? refusedActWords("clear review notes", reading.refusal)
              : "Couldn’t add notes · The draft changed"
          }
          attempt={reading.refusal}
          isStanding={standing === reading}
        />
      )}
    </div>
  );
}

/** Keep the send result with its original locations after posted notes leave the session. */
export function ReviewSend({
  review,
  posted,
  enabled,
  awaitingConfirmation,
  olderCommit,
  target,
}: {
  readonly review: HostedReview;
  readonly posted: () => void;
  readonly enabled: boolean;
  readonly awaitingConfirmation: boolean;
  readonly olderCommit: boolean;
  readonly target: ReviewTarget;
}): React.JSX.Element {
  const { request, sessionId } = review;
  const { notes } = review.held;
  const words = requestWords(review.identity.hostKind);
  // Keep the review text through a reload. A verdict belongs to the reviewed tip alone.
  const {
    value: [verdict, verdictLabel],
    publish: setVerdict,
  } = useSubjectScopedState<(typeof VERDICTS)[number]>(
    review.session,
    JSON.stringify([target.headCommitId, target.reviewContext, olderCommit]),
    () => VERDICTS[0],
  );
  const { body: summary = "", write: setSummary } = useHostedDraft(
    review.session,
    draftKey(target),
  );
  const [result, setResult] = useState<SubmittedReview>();
  const { pending, reading, run } = useReviewAct(review.session, target.requestUrl);
  const busy = pending || awaitingConfirmation;
  const approvalReason = request.viewerIsAuthor
    ? `Authors can’t approve their own ${words.name.toLowerCase()}s`
    : olderCommit
      ? "Review the latest commit before approving"
      : undefined;
  const selected = notes.filter(
    (note) =>
      !note.stranded &&
      "headCommitId" in note.comparison &&
      ((review.currentBranch &&
        note.comparison.scope === "branch" &&
        note.comparison.branch?.name === request.headBranch &&
        note.comparison.branch?.repository === requestRepository(review.identity) &&
        note.comparison.headCommitId === request.headCommitId) ||
        (note.comparison.scope === "changeRequest" &&
          note.comparison.requestNumber === target.changeRequestNumber &&
          note.comparison.requestUrl === target.requestUrl)),
  );
  const canPost =
    enabled &&
    !busy &&
    !(verdict === "approve" && approvalReason) &&
    (verdict !== "comment" || summary.trim() !== "" || selected.length > 0);
  return (
    <div className="meridian-review__send">
      <details>
        <summary>
          Post to {words.short} review · {words.prefix}
          {request.number}
        </summary>
        <div className="meridian-review__line">
          {VERDICTS.map((option) => {
            const [value, label] = option;
            const disabled = value === "approve" && approvalReason !== undefined;
            return (
              <HoverLabel
                key={value}
                textRole="description"
                text={disabled ? approvalReason : undefined}
              >
                <button
                  type="button"
                  className="meridian-diff-pane__toggle"
                  disabled={busy}
                  aria-disabled={disabled}
                  aria-pressed={value === verdict}
                  onClick={() => {
                    if (!disabled) setVerdict(option);
                  }}
                >
                  {label}
                </button>
              </HoverLabel>
            );
          })}
        </div>
        <textarea
          className="meridian-form__input"
          aria-label="Review summary"
          placeholder="Review summary"
          value={summary}
          disabled={busy}
          onChange={(event) => setSummary(event.currentTarget.value || undefined)}
        />
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={!canPost}
          onClick={() => {
            const attempt = {
              request: {
                sessionId,
                ...target,
                notes: selected.map(reviewNoteVersion),
                verdict,
                ...(summary.trim() ? { body: summary } : {}),
                clientIdempotencyKey: crypto.randomUUID(),
              },
              notes: selected,
              submission: { viewer: request.viewerLogin, verdictLabel },
            };
            setResult(undefined);
            run(
              () => submitReview(review, attempt),
              (answer) => {
                const submission = submittedReview(answer, selected);
                setResult(submission);
                if (
                  answer.verdictFailure === undefined &&
                  (answer.reviewUrl || submission.isComplete)
                ) {
                  setVerdict(VERDICTS[0]);
                }
                if (submission.isComplete) posted();
              },
            );
          }}
        >
          Submit review
        </button>
      </details>
      {!awaitingConfirmation && reading.status === "refused" && (
        <>
          <InlineRefusal {...reading.refusal} />
          <HostingLink label="Check in browser" url={target.requestUrl} />
        </>
      )}
      {result && <ReviewResult result={result} />}
    </div>
  );
}
