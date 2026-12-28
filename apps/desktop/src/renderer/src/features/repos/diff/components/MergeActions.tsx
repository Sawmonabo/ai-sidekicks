import { useState } from "react";
import type {
  ChangeRequestFrame,
  MergeAction,
  MergeMethod,
} from "@ai-sidekicks/contracts/git/hosting";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { failedActWords } from "#renderer/lib/code-words.js";
import { requestRepository, requestWords } from "#renderer/lib/change-request.js";
import { answerLost, callDaemon } from "#renderer/services/daemon/reply.js";
import { actionFailure } from "../../acts/failure.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import type { HostedReview, ReviewTarget } from "../review.js";
import { HostingLink } from "./HostingLink.js";

const METHODS = {
  merge: "Merge commit",
  squash: "Squash",
  rebase: "Rebase",
  fastForward: "Fast-forward",
} satisfies Record<MergeMethod, string>;

/** Confirmation expires when the reviewed target, account, head or available actions change. */
export function MergeActions({
  review,
  target,
  readAt,
  reload,
  refresh,
}: {
  readonly review: HostedReview;
  readonly target: ReviewTarget | undefined;
  readonly readAt: ChangeRequestFrame["readAt"];
  readonly refresh: () => void;
  readonly reload: () => void;
}): React.JSX.Element {
  const { session, sessionId, request, identity, bridge } = review;
  const { merge, viewerLogin } = request;
  const { pending, reading, run, clear } = useReviewAct(session, identity.url);
  const { value: confirmation, publish: choose } = useSubjectScopedState<MergeAction | undefined>(
    session,
    JSON.stringify([target, merge]),
    () => undefined,
  );
  // A local preference change can repeat a frame. Only a new host read settles a lost reply.
  const [awaiting, setAwaiting] = useState<ChangeRequestFrame["readAt"]>();
  const checking = !!awaiting && awaiting === readAt;
  const disabled = !target || !readAt || pending || checking;
  const words = requestWords(identity.hostKind);
  const offered: MergeAction[] = [
    ...merge.methods.map((method) => ({ type: "merge" as const, method })),
    ...merge.autoMethods.map((method) => ({ type: "enableAutoMerge" as const, method })),
  ];
  if (merge.canCancel && merge.autoMethod)
    offered.push({ type: "cancelAutoMerge", method: merge.autoMethod });
  const method = confirmation?.method;
  return (
    <>
      {merge.blockers.length > 0 && (
        <section>
          <h3 className="meridian-review__heading">Merge requirements</h3>
          {merge.blockers.map((reason) => (
            <div key={reason}>
              <HostingLink url={identity.url} label={reason} />
            </div>
          ))}
        </section>
      )}
      {merge.autoMerge && (
        <div>Auto-merge enabled{merge.autoMethod && " · " + METHODS[merge.autoMethod]}</div>
      )}
      {checking && (
        <AnnouncedLine element="div" politeness="polite" words="Checking merge status…" />
      )}
      {review.writable && offered.length > 0 && (
        <div className="meridian-review__line">
          {!target ? (
            <button type="button" className="meridian-clickable-word" onClick={reload}>
              Review the latest diff for merge options
            </button>
          ) : confirmation ? (
            <div className="meridian-review__card">
              <div>
                <bdi>{requestRepository(identity)}</bdi> · {words.prefix}
                {identity.number} → <bdi>{target.reviewContext.baseBranch}</bdi>
              </div>
              <div>
                {method && METHODS[method] + " · "}
                <bdi>{viewerLogin}</bdi> · <code>{target.headCommitId}</code>
              </div>
              {confirmation.type === "enableAutoMerge" && (
                <div>
                  {identity.hostKind === "github"
                    ? "GitHub may also merge later pushes from people with write access."
                    : "GitLab cancels auto-merge when new commits are pushed to this branch."}
                </div>
              )}
              <div className="meridian-review__line">
                <button
                  className="meridian-action-button meridian-action-button--compact meridian-accent-fill"
                  type="button"
                  disabled={disabled}
                  onClick={() => {
                    const { headCommitId, reviewContext } = target;
                    run(async () => {
                      const reply = await callDaemon(bridge, "git.changeRequest.merge", {
                        sessionId,
                        request: identity,
                        headCommitId,
                        reviewContext,
                        action: confirmation,
                      });
                      if (answerLost(reply) || reply.status === "served") setAwaiting(readAt);
                      choose(undefined);
                      refresh();
                      return reply;
                    });
                  }}
                >
                  Confirm {actionName(confirmation).toLowerCase()}
                </button>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  disabled={pending}
                  onClick={() => {
                    clear();
                    choose(undefined);
                  }}
                >
                  Back
                </button>
              </div>
            </div>
          ) : (
            offered.map((action) => (
              <button
                key={JSON.stringify(action)}
                type="button"
                className="meridian-clickable-word"
                disabled={disabled}
                onClick={() => {
                  clear();
                  choose(action);
                }}
              >
                {actionName(action)}
                {" · " + METHODS[action.method]}…
              </button>
            ))
          )}
        </div>
      )}
      {reading.status === "refused" && (
        <InlineRefusal
          code="request-merge"
          detail={failedActWords("confirm merge status", actionFailure(reading.refusal))}
          attempt={reading}
          action={<HostingLink label="Check in browser" url={identity.url} />}
        />
      )}
    </>
  );
}

function actionName(action: MergeAction): string {
  switch (action.type) {
    case "merge":
      return "Merge now";
    case "enableAutoMerge":
      return "Merge when ready";
    case "cancelAutoMerge":
      return "Cancel auto-merge";
  }
}
