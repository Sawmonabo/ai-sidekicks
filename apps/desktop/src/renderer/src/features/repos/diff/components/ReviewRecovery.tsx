import { useState } from "react";
import type {
  GitReviewSubmitRequest,
  GitReviewSubmitResponse,
  PendingReview,
  ReviewResolution,
} from "@ai-sidekicks/contracts/git/hosting";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { requestWords } from "#renderer/lib/change-request.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import { noteLocation, type ReviewSession } from "../review.js";
import { HostingLink } from "./HostingLink.js";

/** A check can finish after the receipt leaves the live list. Keep its outcome on screen. */
export interface RecoveredReview {
  readonly request: GitReviewSubmitRequest;
  readonly response: GitReviewSubmitResponse;
}

/** Interrupted submissions belong to the session even if its branch or account changed. */
export function ReviewRecovery({
  review,
  submissions,
  notes,
  recovered,
  record,
}: {
  readonly review: ReviewSession;
  readonly submissions: readonly PendingReview[];
  readonly notes: readonly ReviewNote[];
  readonly recovered: RecoveredReview | undefined;
  readonly record: (review: RecoveredReview) => void;
}): React.JSX.Element {
  const { session, sessionId, bridge } = review;
  const { pending, reading, run } = useReviewAct(session, sessionId);
  const [dismissed, setDismissed] = useState<string>();
  const response = recovered?.response;
  return (
    <>
      {submissions.map((submission) => (
        <CheckReview
          key={submission.request.clientIdempotencyKey}
          submission={submission}
          notes={notes}
          pending={pending}
          check={(resolution) => {
            const { request } = submission;
            run(
              () =>
                callDaemon(bridge, "git.review.recover", {
                  sessionId,
                  clientIdempotencyKey: request.clientIdempotencyKey,
                  ...(resolution === undefined ? {} : { resolution }),
                }),
              (answer) => record({ request, response: answer }),
            );
          }}
        />
      ))}
      {reading.status === "refused" && <InlineRefusal {...reading.refusal} />}
      {recovered && response && dismissed !== recovered.request.clientIdempotencyKey && (
        <div className="meridian-review__card" role="status">
          {response.reviewUrl ? "Publication confirmed" : "Nothing posted"}
          {" · "}
          <HostingLink label="Open in browser" url={recovered.request.requestUrl} />
          {response.verdictFailure && <div>{response.verdictFailure}</div>}
          {response.failures.map(({ noteId, reason }) => (
            <div key={noteId}>
              {notes.filter((note) => note.noteId === noteId).map(noteLocation)} · {reason}
            </div>
          ))}
          {recovered.request.body && !response.summaryPosted && (
            <>
              <div>Unsent summary</div>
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
