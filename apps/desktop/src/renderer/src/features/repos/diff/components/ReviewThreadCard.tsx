import type { ReviewThread } from "@ai-sidekicks/contracts/git/hosting";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { formatDateTime } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { draftKey, useHostedDraft } from "../hooks/useHostedDraft.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import type { HostedReview } from "../review.js";
import { SendToAgent } from "./SendToAgent.js";

// Preserve the original reply anchor with the draft when a thread moves off a line.
const ATTEMPTS = new HeldValueKey<
  Map<
    string,
    {
      body: string;
      afterCommentId: ReviewThread["comments"][number]["commentId"];
    }
  >
>();

/** A posted thread, at its line when available and in Discussion otherwise. */
export function ReviewThreadCard({
  review,
  thread,
  selected,
}: {
  readonly review: HostedReview;
  readonly thread: ReviewThread;
  readonly selected: boolean;
}): React.JSX.Element {
  const { bridge, sessionId, request } = review;
  const { threadId, comments } = thread;
  const first = comments[0];
  const locale = useClockLocale();
  const key = draftKey(request, threadId);
  const { body: reply, write: setReply } = useHostedDraft(review.session, key);
  const { pending, reading, run } = useReviewAct(review.session, key);
  const attempts = review.session.heldValues.valueOf(ATTEMPTS, () => new Map());
  const target = {
    sessionId,
    changeRequestNumber: request.number,
    requestUrl: request.url,
    reviewContext: request.reviewContext,
    threadId,
  };
  const count = comments.length - 1;
  const where =
    thread.path === undefined
      ? ""
      : thread.line === undefined
        ? thread.path
        : `${thread.path}:${thread.line}`;
  return (
    <details
      className="meridian-review__card"
      open={selected || thread.state === "open" || reply !== undefined}
    >
      <summary>
        {where} {first.author} <Chip label={thread.state} /> · {count}{" "}
        {count === 1 ? "reply" : "replies"}
      </summary>
      {comments.map((comment) => (
        <div className="meridian-review__comment" key={comment.commentId}>
          <b>{comment.author}</b> · {formatDateTime(comment.createdAt, locale)}
          <div className="meridian-review__words">{comment.body}</div>
        </div>
      ))}
      <div className="meridian-review__line">
        {(review.writable || reply !== undefined) && (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => {
              attempts.delete(key);
              setReply(reply === undefined ? "" : undefined);
            }}
          >
            {reply === undefined ? "Reply" : "Cancel"}
          </button>
        )}
        {review.writable && thread.state === "open" && (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => run(() => callDaemon(bridge, "git.reviewThread.resolve", target))}
          >
            Resolve
          </button>
        )}
        <SendToAgent
          key={JSON.stringify([key, request.headCommitId, comments.at(-1)?.commentId])}
          review={review}
          label="Send to the Sidekick"
          content={() =>
            [where, ...comments.map(({ author, body }) => `${author}: ${body}`)].join("\n")
          }
        />
      </div>
      {reply !== undefined && (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (!review.writable || !reply.trim() || pending) return;
            run(async () => {
              const attempt = attempts.get(key);
              const afterCommentId =
                attempt?.body === reply
                  ? attempt.afterCommentId
                  : (comments.at(-1) ?? first).commentId;
              attempts.set(key, { body: reply, afterCommentId });
              const result = await callDaemon(bridge, "git.reviewThread.reply", {
                ...target,
                afterCommentId,
                body: reply,
              });
              if (result.status === "served") {
                attempts.delete(key);
                setReply(undefined);
              }
              return result;
            });
          }}
        >
          <textarea
            aria-label="Reply"
            value={reply}
            readOnly={!review.canEdit}
            disabled={pending}
            className="meridian-form__input"
            onChange={(event) => setReply(event.currentTarget.value)}
          />
          <button
            type="submit"
            className="meridian-clickable-word"
            disabled={!review.writable || pending || !reply.trim()}
          >
            Post reply
          </button>
        </form>
      )}
      {reading.status === "refused" && <InlineRefusal {...reading.refusal} />}
    </details>
  );
}
