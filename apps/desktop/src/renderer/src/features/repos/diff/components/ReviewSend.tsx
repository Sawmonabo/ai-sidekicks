import { useRef, useState } from "react";
import type {
  GitHostKind,
  GitReviewSubmitResponse,
  ReviewSubmitVerdict,
} from "@ai-sidekicks/contracts/git/hosting";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { requestWords } from "#renderer/lib/change-request.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { reviewNoteVersion } from "#renderer/services/daemon/session/review-note.js";
import { useDraftSaveLine } from "#renderer/store/session/hooks/useDraftSaveLine.js";
import { useNotesTransfer, useReviewAct } from "../hooks/useReviewAct.js";
import {
  noteLocation,
  type HostedReview,
  type ReviewSession,
  type ReviewTarget,
} from "../review.js";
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
    ? "Save or cancel your note edits first."
    : isLive && placed === undefined
      ? "Send from the chat box while the sidekick is working"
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
            {placed ? "Clear notes added to the draft" : "Steer the sidekick"}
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
  kind,
  posted,
  enabled,
  initialSummary,
  awaitingConfirmation,
  olderCommit,
  target,
}: {
  readonly review: HostedReview;
  readonly kind: GitHostKind | undefined;
  readonly posted: () => void;
  readonly enabled: boolean;
  readonly initialSummary: string;
  readonly awaitingConfirmation: boolean;
  readonly olderCommit: boolean;
  readonly target: ReviewTarget;
}): React.JSX.Element {
  const { bridge, request, sessionId } = review;
  const { notes } = review.held;
  const words = requestWords(kind);
  // Keep the review text through a reload. A verdict belongs to the reviewed tip alone.
  const { value: verdict, publish: setVerdict } = useSubjectScopedState<ReviewSubmitVerdict>(
    review.session,
    JSON.stringify([target.headCommitId, target.reviewContext, olderCommit]),
    () => "comment",
  );
  const [summary, setSummary] = useState(initialSummary);
  const retry = useRef<{ content: string; clientIdempotencyKey: string } | undefined>(undefined);
  const [result, setResult] = useState<{
    readonly response: GitReviewSubmitResponse;
    readonly locations: ReadonlyMap<string, string>;
  }>();
  const { pending, reading, run } = useReviewAct(review.session, target.requestUrl);
  const busy = pending || awaitingConfirmation;
  const approvalReason = request.viewerIsAuthor
    ? `You opened this ${words.name.toLowerCase()} and can't approve it.`
    : olderCommit
      ? "Review the latest commit before approving."
      : undefined;
  const hasNotes = notes.some(
    (note) =>
      !note.stranded &&
      "headCommitId" in note.comparison &&
      (note.comparison.requestNumber === undefined ||
        (note.comparison.requestNumber === target.changeRequestNumber &&
          note.comparison.requestUrl === target.requestUrl)),
  );
  const canPost =
    enabled &&
    !busy &&
    !(verdict === "approve" && approvalReason) &&
    (verdict !== "comment" || summary.trim() !== "" || hasNotes);
  const response = result?.response;
  return (
    <div className="meridian-review__send">
      <details>
        <summary>
          Post to {words.short} review · {words.prefix}
          {request.number}
        </summary>
        <div className="meridian-review__line">
          {VERDICTS.map(([value, label]) => {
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
                    if (!disabled) setVerdict(value);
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
          onChange={(event) => setSummary(event.currentTarget.value)}
        />
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={!canPost}
          onClick={() => {
            const submission = {
              sessionId,
              ...target,
              verdict,
              ...(summary.trim() ? { body: summary } : {}),
            };
            const content = JSON.stringify(submission);
            const attempt =
              retry.current?.content === content
                ? retry.current
                : { content, clientIdempotencyKey: crypto.randomUUID() };
            retry.current = attempt;
            setResult(undefined);
            run(
              () =>
                callDaemon(bridge, "git.review.submit", {
                  ...submission,
                  clientIdempotencyKey: attempt.clientIdempotencyKey,
                }),
              (answer) => {
                retry.current = undefined;
                setResult({
                  response: answer,
                  locations: new Map(notes.map((note) => [note.noteId, noteLocation(note)])),
                });
                const complete =
                  answer.verdictFailure === undefined && answer.failures.length === 0;
                if (answer.summaryPosted) setSummary("");
                if (answer.verdictFailure === undefined && (answer.reviewUrl || complete)) {
                  setVerdict("comment");
                }
                if (complete) posted();
              },
            );
          }}
        >
          Submit review
        </button>
      </details>
      {reading.status === "refused" && (
        <>
          <InlineRefusal {...reading.refusal} />
          <HostingLink label="Check in browser" url={target.requestUrl} />
        </>
      )}
      {response?.postedNoteIds.map((id) => (
        <div key={id}>{result?.locations.get(id) ?? "Note"} · sent</div>
      ))}
      {response?.failures.map(({ noteId, reason }) => (
        <div role="alert" key={noteId}>
          {result?.locations.get(noteId) ?? "Note"} · {reason}
        </div>
      ))}
      {response?.verdictFailure !== undefined && <div role="alert">{response.verdictFailure}</div>}
      {response && response.failures.length === 0 && response.verdictFailure === undefined && (
        <div role="status">
          Review posted <HostingLink label="Open in browser" url={response.reviewUrl} />
        </div>
      )}
    </div>
  );
}
