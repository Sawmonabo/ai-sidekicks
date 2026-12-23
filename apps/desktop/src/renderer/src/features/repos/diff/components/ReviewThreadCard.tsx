import { useState } from "react";
import type { ReviewThread } from "@ai-sidekicks/contracts/git/hosting";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { formatDateTime } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import type { HostedReview } from "../review.js";
import { SendToAgent } from "./SendToAgent.js";

/** A posted thread, at its line when available and in Conversation otherwise. */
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
  const [reply, setReply] = useState<string>();
  const { pending, reading, run } = useReviewAct(bridge, threadId);
  const target = {
    sessionId,
    changeRequestNumber: request.number,
    requestUrl: request.url,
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
    <details className="meridian-review__card" open={selected || thread.state === "open"}>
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
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending}
          onClick={() => setReply(reply === undefined ? "" : undefined)}
        >
          {reply === undefined ? "Reply" : "Cancel"}
        </button>
        {thread.state === "open" && (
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
          review={review}
          label="Send to the sidekick"
          content={() =>
            [where, ...comments.map(({ author, body }) => `${author}: ${body}`)].join("\n")
          }
        />
      </div>
      {reply !== undefined && (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (!reply.trim() || pending) return;
            run(
              () => callDaemon(bridge, "git.reviewThread.reply", { ...target, body: reply }),
              () => {
                setReply(undefined);
              },
            );
          }}
        >
          <textarea
            aria-label="Reply"
            value={reply}
            disabled={pending}
            className="meridian-form__input"
            onChange={(event) => setReply(event.currentTarget.value)}
          />
          <button
            type="submit"
            className="meridian-clickable-word"
            disabled={pending || !reply.trim()}
          >
            Post reply
          </button>
        </form>
      )}
      {reading.status === "refused" && <InlineRefusal {...reading.refusal} />}
    </details>
  );
}
