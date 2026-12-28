import { useState } from "react";
import type {
  GitReviewSubmitRequest,
  PendingReview,
  ReviewResolution,
} from "@ai-sidekicks/contracts/git/hosting";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { requestWords } from "#renderer/lib/change-request.js";
import {
  checkReview,
  submitReview,
  type ReviewAttempt,
  type useReviewAttempts,
} from "../hooks/useHostedDraft.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import {
  noteLocation,
  submittedReview,
  type SubmittedReview,
  type ReviewSession,
} from "../review.js";
import { ReviewResult } from "./ReviewResult.js";
import { HostingLink } from "./HostingLink.js";

/** A check can finish after the receipt leaves the live list. Keep its outcome on screen. */
export interface RecoveredReview extends SubmittedReview {
  readonly request: GitReviewSubmitRequest;
}

/** Interrupted submissions belong to the session even if its branch or account changed. */
export function ReviewRecovery({
  review,
  submissions,
  attempts,
  notes,
  recovered,
  record,
}: {
  readonly review: ReviewSession;
  readonly submissions: readonly PendingReview[];
  readonly attempts: ReturnType<typeof useReviewAttempts>;
  readonly notes: readonly ReviewNote[];
  readonly recovered: RecoveredReview | undefined;
  readonly record: (review: RecoveredReview) => void;
}): React.JSX.Element {
  const { session, sessionId } = review;
  const { pending, reading, run } = useReviewAct(session, sessionId);
  const [dismissed, setDismissed] = useState<string>();
  const interrupted = attempts.filter(
    (attempt) =>
      attempt.interrupted &&
      !submissions.some(
        ({ request }) => request.clientIdempotencyKey === attempt.request.clientIdempotencyKey,
      ),
  );
  function check(attempt: ReviewAttempt, resolution?: ReviewResolution) {
    run(
      () => checkReview(review, attempt, resolution),
      (answer) => record({ request: attempt.request, ...submittedReview(answer, attempt.notes) }),
    );
  }
  return (
    <>
      {interrupted.map((attempt) => {
        const { request, submission } = attempt;
        const disabled = pending || !review.canEdit;
        return (
          <div key={request.clientIdempotencyKey} className="meridian-review__card">
            Review not confirmed ·{" "}
            <HostingLink label={request.requestUrl} url={request.requestUrl} />
            <div>
              <code>{request.headCommitId.slice(0, 8)}</code>
              {submission && (
                <>
                  {" "}
                  · <bdi>{submission.viewer}</bdi> · {submission.verdictLabel}
                </>
              )}
            </div>
            {request.body && <div className="meridian-review__words">{request.body}</div>}
            {attempt.notes.map((note) => (
              <div key={note.noteId}>
                {noteLocation(note)} · {note.body}
              </div>
            ))}
            <div className="meridian-review__line">
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={disabled}
                onClick={() => check(attempt)}
              >
                Check previous review
              </button>
              {submission && (
                <button
                  type="button"
                  className="meridian-clickable-word"
                  disabled={disabled || !review.held.ready || !!review.held.edits.size}
                  onClick={() =>
                    run(
                      () => submitReview(review, attempt),
                      (answer) => record({ request, ...submittedReview(answer, attempt.notes) }),
                    )
                  }
                >
                  Retry original review
                </button>
              )}
            </div>
          </div>
        );
      })}
      {submissions.map((submission) => (
        <CheckReview
          key={submission.request.clientIdempotencyKey}
          submission={submission}
          notes={notes}
          pending={
            pending ||
            !review.canEdit ||
            attempts.some(
              (attempt) =>
                !attempt.interrupted &&
                attempt.request.clientIdempotencyKey === submission.request.clientIdempotencyKey,
            )
          }
          check={(resolution) => {
            const { request, noteIds } = submission;
            const saved = attempts.find(
              (item) => item.request.clientIdempotencyKey === request.clientIdempotencyKey,
            );
            const ids = new Set(noteIds);
            check(
              { request, notes: saved?.notes ?? notes.filter((note) => ids.has(note.noteId)) },
              resolution,
            );
          }}
        />
      ))}
      {reading.status === "refused" && <InlineRefusal {...reading.refusal} />}
      <StandingContent>
        {recovered && dismissed !== recovered.request.clientIdempotencyKey && (
          <div className="meridian-review__card">
            <ReviewResult result={recovered} checkedUrl={recovered.request.requestUrl} />
            {recovered.request.body && !recovered.response.summaryPosted && (
              <>
                <AnnouncedLine
                  element="div"
                  politeness="polite"
                  words="Unsent summary"
                  attempt={recovered.response}
                />
                <div className="meridian-review__words">{recovered.request.body}</div>
              </>
            )}
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={() => setDismissed(recovered.request.clientIdempotencyKey)}
            >
              Dismiss
            </button>
          </div>
        )}
      </StandingContent>
    </>
  );
}

function CheckReview({
  submission,
  notes,
  pending,
  check,
}: {
  readonly submission: PendingReview;
  readonly notes: readonly ReviewNote[];
  readonly pending: boolean;
  readonly check: (resolution?: ReviewResolution) => void;
}): React.JSX.Element {
  const { request, hostKind, noteIds } = submission;
  const words = requestWords(hostKind);
  const [resolution, setResolution] = useState<ReviewResolution>({
    postedNoteIds: [],
    verdictPosted: false,
    summaryPosted: false,
  });
  const [verified, setVerified] = useState(false);
  const { postedNoteIds, summaryPosted, verdictPosted } = resolution;
  return (
    <div className="meridian-review__card">
      Review awaiting confirmation ·{" "}
      <HostingLink
        label={`${words.name} ${words.prefix}${request.changeRequestNumber} in browser`}
        url={request.requestUrl}
      />
      <div>
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending}
          onClick={() => check()}
        >
          Check previous review
        </button>
      </div>
      <details>
        <summary>Confirm what posted</summary>
        <p>Mark only items you see on the request. Saving sends nothing.</p>
        {request.verdict !== "comment" && (
          <div>
            <label>
              <input
                type="checkbox"
                disabled={pending}
                checked={verdictPosted}
                onChange={() => setResolution({ ...resolution, verdictPosted: !verdictPosted })}
              />
              {request.verdict === "approve" ? "Approval" : "Request for changes"}
            </label>
          </div>
        )}
        {request.body && (
          <div>
            <label>
              <input
                type="checkbox"
                disabled={pending}
                checked={summaryPosted}
                onChange={() => setResolution({ ...resolution, summaryPosted: !summaryPosted })}
              />
              Summary · {request.body}
            </label>
          </div>
        )}
        {noteIds.map((id) => {
          const note = notes.find((item) => item.noteId === id);
          const posted = postedNoteIds.includes(id);
          return (
            <div key={id}>
              <label>
                <input
                  type="checkbox"
                  disabled={pending}
                  checked={posted}
                  onChange={() =>
                    setResolution({
                      ...resolution,
                      postedNoteIds: posted
                        ? postedNoteIds.filter((item) => item !== id)
                        : [...postedNoteIds, id],
                    })
                  }
                />
                {note ? `${noteLocation(note)} · ${note.body}` : id}
              </label>
            </div>
          );
        })}
        <div>
          <label>
            <input
              type="checkbox"
              disabled={pending}
              checked={verified}
              onChange={() => setVerified(!verified)}
            />
            I checked this review and cleared its leftover drafts on the host.
          </label>
        </div>
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending || !verified}
          onClick={() => check(resolution)}
        >
          {postedNoteIds.length || summaryPosted || verdictPosted
            ? "Save confirmed items"
            : "Nothing posted · keep notes"}
        </button>
      </details>
    </div>
  );
}
