import { useMemo, useRef, useState } from "react";
import { formatDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { MergeRequirements } from "./MergeRequirements.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { requestRepository, requestWords } from "#renderer/lib/change-request.js";
import {
  CHANGE_REQUEST_REVIEW_DECISION_PRESENTATION,
  requestStatePresentation,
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
  current,
  diff,
  retryLost,
  jump,
}: {
  readonly review: HostedReview;
  readonly current: boolean;
  readonly diff: DiffModel | undefined;
  readonly retryLost: (() => void) | undefined;
  readonly jump: (line: ReviewLine) => void;
}): React.JSX.Element {
  const { request } = review;
  const { reviews, requestedReviewers, state, mergeable, reviewDecision, threads, checks } =
    request;
  const [opened, setOpened] = useState<string>();
  const reviewers = useRef<HTMLDivElement>(null);
  const checksPanel = useRef<HTMLDetailsElement>(null);
  const discussion = useRef<HTMLDetailsElement>(null);
  const locale = useClockLocale();
  const words = requestWords(review.identity.hostKind);
  const summary = request.description?.trim().split(/\r?\n/u, 1)[0];
  const verdicts = new Map(reviews.map(({ reviewer, verdict }) => [reviewer, verdict]));
  const pending = new Set(requestedReviewers);
  const unresolved = threads.filter((thread) => thread.state === "open").length;
  const lines = useMemo(() => threads.map(threadLine), [threads]);
  const anchors = useHunkLines(diff, lines);
  return (
    <>
      <div className="meridian-review__line">
        <bdi>{requestRepository(review.identity)}</bdi>
        <HostingLink
          label={`${words.service} ${words.prefix}${request.number}`}
          url={request.url}
        />
        <bdi>{request.title}</bdi>
        <Status label={state} status={requestStatePresentation(state, words.name)} />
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
      {summary && (
        <details className="meridian-review__card">
          <summary className="meridian-review__summary">
            Description · <bdi>{summary}</bdi>
          </summary>
          <div className="meridian-review__words">{request.description}</div>
        </details>
      )}
      <MergeRequirements
        review={review}
        reviewers={reviewers}
        checks={checksPanel}
        discussion={discussion}
      />
      <div ref={reviewers} tabIndex={-1}>
        {verdicts.size === 0 ? (
          <div>{NO_REVIEWER_VERDICT_COPY}</div>
        ) : (
          <section>
            <h3 className="meridian-review__heading">Reviews</h3>
            {Array.from(verdicts, ([reviewer, verdict]) => (
              <div className="meridian-review__line" key={reviewer}>
                <bdi>{reviewer}</bdi>
                <Status
                  label={verdict === "changesRequested" ? "changes requested" : verdict}
                  status={REVIEWER_VERDICT_PRESENTATION[verdict]}
                />
              </div>
            ))}
          </section>
        )}
        {pending.size > 0 && (
          <section>
            <h3 className="meridian-review__heading">Review requested</h3>
            {Array.from(pending, (name) => (
              <div key={name}>
                <bdi>{name}</bdi>
              </div>
            ))}
          </section>
        )}
      </div>
      {checks.length > 0 && (
        <details ref={checksPanel} open={checks.some((check) => check.status === "failure")}>
          <summary>Checks · {checks.length}</summary>
          {checks.map((check) => {
            const expanded = current && check.checkId === opened;
            return (
              <div key={check.checkId}>
                <div className="meridian-review__line">
                  <Status
                    status={CHECK_STATUS_PRESENTATION[check.status]}
                    label={CHECK_STATUS_PRESENTATION[check.status].meaning}
                  />
                  {current && check.status === "failure" ? (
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
      <details ref={discussion} open={unresolved > 0}>
        <summary>
          Discussion · {request.comments.length + threads.length} · {unresolved} unresolved
        </summary>
        {request.comments.map((comment) => (
          <div key={comment.commentId} className="meridian-review__comment">
            <bdi>{comment.author}</bdi> · {formatDateTime(comment.createdAt, locale)}
            <div className="meridian-review__words">{comment.body}</div>
          </div>
        ))}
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
