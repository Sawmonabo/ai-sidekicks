import "./CheckoutReview.css";
import { useMemo, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { requestWords } from "#renderer/lib/change-request.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useChangeRequests } from "#renderer/services/daemon/session/hooks/useChangeRequests.js";
import { useReviewNotes } from "#renderer/services/daemon/session/hooks/useReviewNotes.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import {
  heldIdAsWireId,
  isLiveRunState,
  readRunState,
} from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { canUseProjectFolder } from "#renderer/store/projects/list.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { BasePicker } from "../../acts/components/BasePicker.js";
import { ShipStrip } from "../../acts/components/ShipStrip.js";
import { useBranchContext } from "../../acts/hooks/useBranchContext.js";
import { useCheckoutDiff } from "../hooks/useCheckoutDiff.js";
import { diffFileChangeCounts } from "../model.js";
import type { HostedReview, ReviewSession } from "../review.js";
import { CommitPicker } from "./CommitPicker.js";
import { ComparisonChanges } from "./ComparisonChanges.js";
import { HeldNote } from "./HeldNote.js";
import { HostedRequest } from "./HostedRequest.js";
import { ReviewSend, SteerWithNotes } from "./ReviewSend.js";

/** The session's pinned comparison, held notes and independently refreshed Git facts. */
export function CheckoutReview({
  bridge,
  session,
}: {
  readonly bridge: PlatformBridge;
  readonly session: SessionStore;
}): React.JSX.Element {
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const { session: entry, project } = useSessionProject(
    sessionDirectoryFeedFor(bridge),
    projectListFeedFor(bridge),
    sessionId,
  );
  const repoMountId =
    entry?.shape === "project" &&
    entry.workflowDefinitionId === undefined &&
    project?.vcsType === "git" &&
    canUseProjectFolder(project)
      ? project.repoMountId
      : undefined;
  const runs = useSessionPartition(session, "run");
  const isLive =
    entry?.workStartedAt !== undefined ||
    Object.values(runs).some((run) => {
      const current = run.state === undefined ? undefined : readRunState(run.state);
      return current !== undefined && isLiveRunState(current);
    });
  const review: ReviewSession = { bridge, session, sessionId, isLive };
  const branch = useBranchContext(bridge, session, sessionId, Boolean(repoMountId));
  const context = branch.state.kind === "loaded" ? branch.state.value : undefined;
  const held = useReviewNotes(session, bridge);
  const { notes } = held;
  const checkout = useCheckoutDiff(review, branch.change);
  const { select, selection, state, showNotes } = checkout;
  const comparison = selection?.comparison;
  const diff = state.kind === "loaded" ? state.value : undefined;
  const showingRequest = comparison?.scope === "changeRequest";
  const [base, setBase] = useState<string>();
  const [picked, setPicked] = useState<number>();
  const host = useChangeRequests(
    bridge,
    sessionId,
    repoMountId && (showingRequest || (showNotes && context?.hostKind))
      ? (context?.headBranch ?? repoMountId)
      : undefined,
    "full",
  );
  const kind = host.hostKind ?? context?.hostKind;
  const words = requestWords(kind);
  const requests = host.requests ?? context?.changeRequests ?? [];
  const newest = requests.find((item) => item.state === "open") ?? requests[0];
  const number =
    showingRequest && !showNotes
      ? comparison.changeRequestNumber
      : (requests.find((item) => item.number === picked)?.number ?? newest?.number);
  const request = host.details?.find((item) => item.number === number);
  const hosted: HostedReview | undefined = request && {
    ...review,
    request,
  };
  const loadedHead = diff?.commits?.[0]?.commitId;
  const sameRequest = showingRequest && comparison.changeRequestNumber === number;
  const moved = sameRequest && request && loadedHead && request.headCommitId !== loadedHead;
  const reason = moved
    ? `${words.name} moved on — reload`
    : branch.change && branch.change !== checkout.change
      ? "Tree changed — reload"
      : undefined;
  const visibleNotes = useMemo(
    () =>
      notes.filter((note) => {
        if (!comparison || note.comparison.scope !== comparison.scope) return false;
        if (comparison.scope === "changes") return true;
        if (
          comparison.scope === "changeRequest" &&
          note.comparison.requestNumber !== comparison.changeRequestNumber
        )
          return false;
        if (
          "headCommitId" in note.comparison &&
          note.comparison.headCommitId !== (comparison.commitId ?? loadedHead)
        )
          return false;
        return note.comparison.base === (diff?.baseCommitId ?? diff?.baseRef);
      }),
    [notes, comparison, loadedHead, diff],
  );
  const counts = useMemo(
    () =>
      diff?.files.reduce(
        (total, file) => {
          const { insertions, deletions } = diffFileChangeCounts(file);
          total.insertions += insertions;
          total.deletions += deletions;
          return total;
        },
        { insertions: 0, deletions: 0 },
      ),
    [diff],
  );
  function openRequest(changeRequestNumber: number): void {
    setPicked(changeRequestNumber);
    select({ scope: "changeRequest", changeRequestNumber, sessionId });
  }
  function openBranch(selected = base): void {
    setBase(selected);
    select({ scope: "branch", sessionId, ...(selected === undefined ? {} : { base: selected }) });
  }
  return (
    <div className="meridian-diff-pane meridian-review">
      <div className="meridian-review__line meridian-review__tabs">
        <button
          type="button"
          className="meridian-diff-pane__toggle"
          aria-pressed={!showNotes && comparison?.scope === "changes"}
          onClick={() => select({ scope: "changes", sessionId })}
        >
          Changes{" "}
          {context?.uncommittedFileCount ??
            (comparison?.scope === "changes" ? diff?.files.length : "")}
        </button>
        {repoMountId && (
          <>
            <button
              type="button"
              className="meridian-diff-pane__toggle"
              aria-pressed={!showNotes && comparison?.scope === "branch"}
              onClick={() => openBranch()}
            >
              Branch {context?.aheadOfBase}
            </button>
            <button
              type="button"
              className="meridian-diff-pane__toggle"
              disabled={number === undefined}
              aria-pressed={!showNotes && showingRequest}
              onClick={() => {
                if (number !== undefined) openRequest(number);
              }}
            >
              {number === undefined
                ? `No ${words.name.toLowerCase()} yet`
                : requests.length > 1
                  ? `${words.short}s ${requests.length}`
                  : `${words.name} ${words.prefix}${number}`}
            </button>
          </>
        )}
        {notes.length > 0 && (
          <button
            type="button"
            className="meridian-diff-pane__toggle"
            aria-pressed={showNotes}
            onClick={checkout.openNotes}
          >
            Notes {notes.length}
          </button>
        )}
        {!showNotes && (
          <HoverLabel textRole="description" text={reason}>
            <button type="button" className="meridian-clickable-word" onClick={checkout.reload}>
              {reason && "● "}Reload
            </button>
          </HoverLabel>
        )}
      </div>
      <div className="meridian-review__facts" data-notes={showNotes}>
        {moved && <div>{words.name} moved on — reload before submitting a review.</div>}
        {held.failed && (
          <div>
            Couldn't load notes <TryAgainButton onPress={held.retry} />
          </div>
        )}
        {host.failed && (
          <div>
            Couldn't load {words.name.toLowerCase()} <TryAgainButton onPress={host.retry} />
          </div>
        )}
        {checkout.refreshFailed && !showNotes && (
          <div>
            Couldn't load working folder <TryAgainButton onPress={checkout.reload} />
          </div>
        )}
        {(showNotes || showingRequest) && requests.length > 1 && (
          <div className="meridian-review__line">
            {requests.map((item) => (
              <button
                type="button"
                key={item.number}
                className="meridian-diff-pane__toggle"
                aria-pressed={item.number === number}
                onClick={() => (showNotes ? setPicked(item.number) : openRequest(item.number))}
              >
                {words.prefix}
                {item.number} · {item.state}
              </button>
            ))}
          </div>
        )}
        {!showNotes && comparison && (
          <div className="meridian-review__line">
            {diff && counts && (
              <span>
                {diff.headRef} → {diff.baseRef} · {diff.files.length}{" "}
                {diff.files.length === 1 ? "file" : "files"}
                {" · "}
                <span className="meridian-review__added">+{counts.insertions}</span>{" "}
                <span className="meridian-review__removed">−{counts.deletions}</span>
              </span>
            )}
            {repoMountId && comparison.scope === "branch" && context && (
              <BasePicker
                base={comparison.base ?? context.baseBranch}
                bridge={bridge}
                repoMountId={repoMountId}
                change={openBranch}
              />
            )}
            {comparison.scope !== "changes" && diff?.commits && (
              <CommitPicker
                commits={diff.commits}
                selected={comparison.commitId}
                change={(commit) => {
                  const { commitId: selected, ...whole } = comparison;
                  if (selected !== commit?.commitId) {
                    select(commit ? { ...whole, commitId: commit.commitId } : whole);
                  }
                }}
              />
            )}
          </div>
        )}
        {showNotes ? (
          <>
            {held.ready && notes.length === 0 && <div>No held notes</div>}
            {notes.map((note) => (
              <HeldNote key={note.noteId} note={note} review={review} jump={checkout.openNote} />
            ))}
            {held.ready && <SteerWithNotes review={review} notes={notes} />}
          </>
        ) : (
          showingRequest &&
          hosted && (
            <HostedRequest
              key={hosted.request.number}
              review={hosted}
              kind={kind}
              diff={diff}
              jump={(line) => select(comparison, line)}
            />
          )
        )}
        {(showNotes || showingRequest) && hosted?.request.state === "open" && (
          <ReviewSend
            key={hosted.request.number}
            review={hosted}
            notes={notes}
            kind={kind}
            headCommitId={(sameRequest ? loadedHead : undefined) ?? hosted.request.headCommitId}
            enabled={held.ready && !host.failed && !moved && (showNotes || diff !== undefined)}
            posted={() => openRequest(hosted.request.number)}
          />
        )}
      </div>
      {!showNotes && comparison && (
        <ComparisonChanges
          state={state}
          readAgain={checkout.reload}
          empty="nothing to review"
          review={{
            session: review,
            comparison,
            notes: visibleNotes,
            hosted,
            target: selection?.target,
          }}
        />
      )}
      {repoMountId && (
        <ShipStrip
          key={repoMountId}
          bridge={bridge}
          sessionId={sessionId}
          repoMountId={repoMountId}
          isLive={isLive}
          branch={branch}
        />
      )}
    </div>
  );
}
