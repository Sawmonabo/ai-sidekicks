import { useState } from "react";
import type {
  ChangeRequestIdentity,
  ChangeRequestDetail,
} from "@ai-sidekicks/contracts/git/hosting";
import type {
  ChangeRequestLink,
  ChangeRequestPreference,
  RequestCleanup,
} from "@ai-sidekicks/contracts/git/links";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { requestLabel, requestRepository } from "#renderer/lib/change-request.js";
import { failedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { actionFailure } from "../../acts/failure.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import type { ReviewSession } from "../review.js";

const CLEANUP = [
  ["ask", "Ask after merge"],
  ["keep", "Keep worktree"],
  ["remove", "Remove if safe"],
] as const satisfies readonly (readonly [RequestCleanup, string])[];

/** Stop and unlink remain available when the hosting account is no longer accessible. */
export function RequestPreferences({
  review,
  request,
  link,
  detail,
  refresh,
}: {
  readonly review: ReviewSession;
  readonly request: ChangeRequestIdentity;
  readonly link: ChangeRequestLink | undefined;
  readonly detail: ChangeRequestDetail | undefined;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { bridge, session, sessionId } = review;
  const state = detail?.state;
  const { pending, reading, run, clear } = useReviewAct(session, request.url);
  const [action, setAction] = useState("");
  function configure(change: ChangeRequestPreference): void {
    setAction(change.kind === "cleanup" ? "change worktree cleanup" : "change watch");
    run(
      () => callDaemon(bridge, "git.changeRequest.configure", { sessionId, request, change }),
      refresh,
    );
  }
  function watch(followUp: boolean): void {
    if (!detail) return;
    configure({ kind: "watch", reviewContext: detail.reviewContext, followUp });
  }
  const watching = link && link.watch !== "off";
  const retryRemoval = link?.cleanupResult !== undefined && link.cleanupResult.kind !== "removed";
  const merged = link?.merged || state === "merged";
  return (
    <section>
      <div className="meridian-review__line">
        {link ? (
          <>
            {link.paused && (
              <AnnouncedLine element="span" words="Watch paused" politeness="polite" />
            )}
            {!merged && detail?.state === "open" && (
              <details>
                <summary>
                  {link.paused
                    ? "Resume watching"
                    : link.watch === "followUp"
                      ? "Watching · Sidekick follow-up"
                      : watching
                        ? "Watching · Notifications only"
                        : "Watch"}
                </summary>
                <div>
                  <bdi>{requestRepository(request)}</bdi> ·{" "}
                  {requestLabel(request.hostKind, request.number)} · <bdi>{detail.viewerLogin}</bdi>
                </div>
                <div className="meridian-review__line">
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    disabled={pending || (!link.paused && link.watch === "notify")}
                    onClick={() => watch(false)}
                  >
                    Notifications only
                  </button>
                </div>
                <div>New comments, checks and conflicts can wake the Sidekick and use tokens</div>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  disabled={pending || (!link.paused && link.watch === "followUp")}
                  onClick={() => watch(true)}
                >
                  Allow Sidekick follow-up
                </button>
              </details>
            )}
            {watching && (
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={pending}
                onClick={() => configure({ kind: "stopWatching" })}
              >
                Stop watching
              </button>
            )}
            {state !== "closed" && link.cleanupResult?.kind !== "removed" && (
              <details open={merged && (link.cleanup === "ask" || retryRemoval)}>
                <summary>
                  Matching managed worktree ·{" "}
                  {merged && link.cleanup === "ask"
                    ? "Remove if safe?"
                    : CLEANUP.find(([value]) => value === link.cleanup)?.[1]}
                </summary>
                <div className="meridian-review__line">
                  {CLEANUP.map(([value, label]) =>
                    value === "ask" && merged ? null : (
                      <button
                        key={value}
                        className="meridian-diff-pane__toggle"
                        type="button"
                        aria-pressed={
                          value === "remove" && retryRemoval ? undefined : link.cleanup === value
                        }
                        disabled={
                          pending ||
                          (link.cleanup === value && (value !== "remove" || !retryRemoval)) ||
                          (value === "remove" && !state && link.cleanup !== "remove")
                        }
                        onClick={() =>
                          configure({
                            kind: "cleanup",
                            value,
                            ...(value === "remove" &&
                              detail && { reviewContext: detail.reviewContext }),
                          })
                        }
                      >
                        {value === "remove" && retryRemoval
                          ? "Retry safe removal"
                          : value === "remove" && !merged
                            ? "Remove after merge if safe"
                            : label}
                      </button>
                    ),
                  )}
                </div>
              </details>
            )}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={pending}
              onClick={() => {
                setAction("unlink");
                run(
                  () => callDaemon(bridge, "git.changeRequest.unlink", { sessionId, request }),
                  refresh,
                );
              }}
            >
              Unlink
            </button>
          </>
        ) : (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => {
              setAction("link");
              run(
                () =>
                  callDaemon(bridge, "git.changeRequest.link", {
                    sessionId,
                    target: { kind: "url", url: request.url },
                  }),
                refresh,
              );
            }}
          >
            Link {requestLabel(request.hostKind, request.number)}
          </button>
        )}
      </div>
      {link?.merged && link.cleanup === "remove" && !link.cleanupResult && (
        <AnnouncedLine element="div" politeness="polite" words="Worktree removal pending" />
      )}
      {link?.cleanupResult && (
        <AnnouncedLine
          element="div"
          politeness="polite"
          words={
            link.cleanupResult.kind === "removed" ? "Worktree removed" : link.cleanupResult.reason
          }
        />
      )}
      {reading.status === "refused" && (
        <InlineRefusal
          code="request-preference"
          detail={failedActWords(action, actionFailure(reading.refusal))}
          attempt={reading}
          action={
            <button type="button" className="meridian-clickable-word" onClick={clear}>
              Dismiss
            </button>
          }
        />
      )}
    </section>
  );
}
