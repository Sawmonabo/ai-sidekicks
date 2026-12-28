import { useRef } from "react";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import type { ReviewSession } from "../review.js";

/** Queue only the selected thread or failure. A retry reuses its delivery key. */
export function SendToAgent({
  review,
  label,
  content,
}: {
  readonly review: ReviewSession;
  readonly label: string;
  readonly content: () => string;
}): React.JSX.Element {
  const { bridge, sessionId, isLive } = review;
  const { pending, reading, run } = useReviewAct(bridge, sessionId);
  const retry = useRef<{ content: string; clientIdempotencyKey: string } | undefined>(undefined);
  return (
    <>
      <HoverLabel
        textRole="description"
        text={isLive ? "Send from the chat box while the Sidekick is working" : undefined}
      >
        <button
          type="button"
          className="meridian-clickable-word"
          aria-disabled={isLive}
          disabled={pending || !review.canEdit}
          onClick={() => {
            if (isLive) return;
            const words = content();
            const message =
              retry.current?.content === words
                ? retry.current
                : { content: words, clientIdempotencyKey: crypto.randomUUID() };
            retry.current = message;
            run(
              () => callDaemon(bridge, "agent.queueItem.create", { sessionId, ...message }),
              () => {
                retry.current = undefined;
              },
            );
          }}
        >
          {reading.status === "done" ? "Sent" : label}
        </button>
      </HoverLabel>
      {reading.status === "refused" && <InlineRefusal {...reading.refusal} />}
    </>
  );
}
