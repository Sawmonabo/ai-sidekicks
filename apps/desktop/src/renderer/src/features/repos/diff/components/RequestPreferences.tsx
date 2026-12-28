import { useState } from "react";
import type {
  ChangeRequestIdentity,
  ChangeRequestState,
} from "@ai-sidekicks/contracts/git/hosting";
import type {
  ChangeRequestLink,
  ChangeRequestPreference,
  RequestCleanup,
} from "@ai-sidekicks/contracts/git/links";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { requestLabel } from "#renderer/lib/change-request.js";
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
  state,
  refresh,
}: {
  readonly review: ReviewSession;
  readonly request: ChangeRequestIdentity;
  readonly link: ChangeRequestLink | undefined;
  readonly state: ChangeRequestState | undefined;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { bridge, session, sessionId } = review;
  const { pending, reading, run, clear } = useReviewAct(session, request.url);
  const [action, setAction] = useState("");
  function configure(change: ChangeRequestPreference): void {
    setAction(change.kind === "watch" ? "change watch" : "change worktree cleanup");
    run(
      () => callDaemon(bridge, "git.changeRequest.configure", { sessionId, request, change }),
      refresh,
    );
  }
  const watching = link && link.watch !== "off";
  const retryRemoval = link?.cleanupResult?.kind === "kept";
  const merged = link?.merged || state === "merged";
  return (
    <section>
      <div className="meridian-review__line">
        {link ? (
          <>
            {link.paused && (
              <AnnouncedLine element="span" words="Watch paused" politeness="polite" />
            )}
            {!merged && state === "open" && (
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
                <div className="meridian-review__line">
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    disabled={pending || (!link.paused && link.watch === "notify")}
                    onClick={() => configure({ kind: "watch", value: "notify" })}
                  >
                    Notifications only
                  </button>
                </div>
                <div>New comments, checks and conflicts can wake the Sidekick and use tokens</div>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  disabled={pending || (!link.paused && link.watch === "followUp")}
                  onClick={() => configure({ kind: "watch", value: "followUp" })}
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
                onClick={() => configure({ kind: "watch", value: "off" })}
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
                          (link.cleanup === value && !link.cleanupResult) ||
                          (value === "remove" && !state && !retryRemoval)
                        }
                        onClick={() => configure({ kind: "cleanup", value })}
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
      {link?.cleanupResult && (
        <AnnouncedLine
          element="div"
          politeness="polite"
          words={
            link.cleanupResult.kind === "kept" ? link.cleanupResult.reason : "Worktree removed"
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
