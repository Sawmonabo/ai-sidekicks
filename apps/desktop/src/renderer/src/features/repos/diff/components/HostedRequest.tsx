import { useMemo, useState } from "react";
import type { GitHostKind } from "@ai-sidekicks/contracts/git/hosting";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { requestWords } from "#renderer/lib/change-request.js";
import {
  CHANGE_REQUEST_REVIEW_DECISION_PRESENTATION,
  CHANGE_REQUEST_STATE_PRESENTATION,
  CHECK_STATUS_PRESENTATION,
  MERGEABILITY_PRESENTATION,
  NO_REVIEWER_VERDICT_COPY,
  REVIEWER_VERDICT_PRESENTATION,
  type StatusPresentation,
} from "../hosting-status.js";
import { threadLine, type HostedReview, type ReviewLine } from "../review.js";
import { useHunkLines } from "../hooks/useHunkWindows.js";
import type { DiffModel } from "../model.js";
import { CheckLog } from "./CheckLog.js";
import { HostingLink } from "./HostingLink.js";
import { ReviewThreadCard } from "./ReviewThreadCard.js";

/** Host updates change these rows independently of the patch the reader has open. */
export function HostedRequest({
  review,
  kind,
  diff,
  retryLost,
  jump,
}: {
  readonly review: HostedReview;
  readonly kind: GitHostKind | undefined;
  readonly diff: DiffModel | undefined;
  readonly retryLost: (() => void) | undefined;
  readonly jump: (line: ReviewLine) => void;
}): React.JSX.Element {
  const { request } = review;
  const { reviews, requestedReviewers, state, mergeable, reviewDecision, threads, checks } =
    request;
  const [opened, setOpened] = useState<string>();
  const words = requestWords(kind);
  const summary = request.description?.split("\n", 1)[0];
  const unresolved = threads.filter((thread) => thread.state === "open").length;
  const lines = useMemo(() => threads.map(threadLine), [threads]);
  const anchors = useHunkLines(diff, lines);
  return (
    <>
      <div className="meridian-review__line">
        <HostingLink
          label={`${words.service} ${words.prefix}${request.number}`}
          url={request.url}
        />
        <bdi>{request.title}</bdi>
        <Status label={state} status={CHANGE_REQUEST_STATE_PRESENTATION[state]} />
        {request.isDraft && <Chip label="draft" />}
        {mergeable && (
          <Status
            label={mergeable === "mergeable" ? "can merge" : "conflicts"}
            status={MERGEABILITY_PRESENTATION[mergeable]}
          />
        )}
        {reviewDecision && (
          <Status
            label={
              reviewDecision === "approved"
                ? "approved"
                : reviewDecision === "changesRequested"
                  ? "changes requested"
                  : "review required"
            }
            status={CHANGE_REQUEST_REVIEW_DECISION_PRESENTATION[reviewDecision]}
          />
        )}
        <span>
          <bdi>{request.headBranch}</bdi> → <bdi>{request.reviewContext.baseBranch}</bdi>
        </span>
        <bdi>{request.author}</bdi>
      </div>
      {request.description && (
        <details>
          <summary className="meridian-review__summary">{summary || "Description"}</summary>
          <div className="meridian-review__words">{request.description}</div>
        </details>
      )}
      <div className="meridian-review__line">
        <b>Reviews</b>
        {reviews.length === 0 && NO_REVIEWER_VERDICT_COPY}
        {reviews.map(({ reviewer, verdict }) => (
          <span key={reviewer}>
            {reviewer}{" "}
            <Status
              label={verdict === "changesRequested" ? "changes requested" : verdict}
              status={REVIEWER_VERDICT_PRESENTATION[verdict]}
            />
          </span>
        ))}
        {requestedReviewers.map((name) => (
          <span key={name}>{name} · requested</span>
        ))}
      </div>
      {checks.length > 0 && (
        <details open={checks.some((check) => check.status === "failure")}>
          <summary>Checks · {checks.length}</summary>
          {checks.map((check) => {
            const expanded = check.checkId === opened;
            return (
              <div key={check.checkId}>
                <div className="meridian-review__line">
                  <Status
                    status={CHECK_STATUS_PRESENTATION[check.status]}
                    label={CHECK_STATUS_PRESENTATION[check.status].meaning}
                  />
                  {check.status === "failure" ? (
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      aria-expanded={expanded}
                      onClick={() => setOpened(expanded ? undefined : check.checkId)}
                    >
                      {check.name}
                    </button>
                  ) : check.runUrl ? (
                    <HostingLink label={check.name} url={check.runUrl} />
                  ) : (
                    check.name
                  )}
                </div>
                {expanded && check.status === "failure" && (
                  <CheckLog check={check} review={review} />
                )}
              </div>
            );
          })}
        </details>
      )}
      {anchors.failure && (
        <InlineRefusal {...anchors.failure} onTryAgain={retryLost ?? anchors.retry} />
      )}
      <details open={unresolved > 0}>
        <summary>Conversation · {unresolved} unresolved</summary>
        {threads.map((thread, index) => {
          const line = lines[index];
          const anchored = anchors.matches[index];
          return anchored && line ? (
            <div key={thread.threadId}>
              <button type="button" className="meridian-clickable-word" onClick={() => jump(line)}>
                {line.path}:{line.line} · {thread.comments[0].author} · {thread.state}
              </button>
            </div>
          ) : (
            <ReviewThreadCard
              key={thread.threadId}
              review={review}
              thread={thread}
              selected={false}
            />
          );
        })}
      </details>
    </>
  );
}

function Status({
  label,
  status,
}: {
  readonly label: string;
  readonly status: StatusPresentation;
}): React.JSX.Element {
  return (
    <HoverLabel textRole="description" text={status.meaning}>
      <span>
        <Chip label={label} tone={status.tone} />
      </span>
    </HoverLabel>
  );
}
