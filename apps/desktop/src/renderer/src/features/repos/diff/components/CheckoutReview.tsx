import "./CheckoutReview.css";
import { useEffect, useMemo, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { requestWords } from "#renderer/lib/change-request.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { useBranchList } from "#renderer/services/daemon/hooks/useBranchList.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useChangeRequests } from "#renderer/services/daemon/session/hooks/useChangeRequests.js";
import { useReviewNotes } from "#renderer/services/daemon/session/hooks/useReviewNotes.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  heldIdAsWireId,
  isLiveRunState,
  readRunState,
} from "#renderer/services/daemon/wire/identifiers.js";
import type { ReviewView } from "../history.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { canUseProjectFolder } from "#renderer/store/projects/list.js";
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import { BasePicker } from "../../acts/components/BasePicker.js";
import { ShipStrip } from "../../acts/components/ShipStrip.js";
import { useBranchContext } from "#renderer/services/daemon/session/hooks/useBranchContext.js";
import { useCheckoutDiff } from "../hooks/useCheckoutDiff.js";
import { diffChangeCounts, type DiffModel } from "../model.js";
import {
  matchesNoteAnchor,
  selectAllCommits,
  type HostedReview,
  type ReviewSession,
  type ReviewTarget,
} from "../review.js";
import { CommitPicker } from "./CommitPicker.js";
import { ComparisonChanges } from "./ComparisonChanges.js";
import { HeldNote } from "./HeldNote.js";
import { HostedRequest } from "./HostedRequest.js";
import { ReviewRecovery, type RecoveredReview } from "./ReviewRecovery.js";
import { ReviewSend, SteerWithNotes } from "./ReviewSend.js";

/** The session's pinned comparison, held notes and independently refreshed Git facts. */
export function CheckoutReview({
  view,
  session,
  requests: paneRequests,
}: {
  readonly view: ReviewView;
  readonly session: SessionStore;
  readonly requests: PaneOpenRequests;
}): React.JSX.Element {
  const { bridge, history } = view;
  const clock = useClock();
  const [opening] = useState(() => history?.opening);
  const [foldSlot, setFoldSlot] = useState<HTMLSpanElement | null>(null);
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const {
    session: entry,
    project,
    reading,
    retry: retryProject,
  } = useSessionProject(sessionDirectoryFeedFor(bridge), projectListFeedFor(bridge), sessionId);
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
  const held = useReviewNotes(session, bridge);
  const review: ReviewSession = { bridge, session, sessionId, isLive, held };
  const branch = useBranchContext(bridge, session, sessionId, Boolean(repoMountId));
  const context = branch.state.kind === "loaded" ? branch.state.value : undefined;
  const { notes, pendingReviews } = held;
  const { value: recovered, publish: record } = useSubjectScopedState<RecoveredReview | undefined>(
    session,
    sessionId,
    () => undefined,
  );
  const cancelPendingOpen = (): void => paneRequests.cancelFileOpen(sessionId);
  const savedBase = opening?.["base"];
  const branches = useBranchList(bridge, savedBase ? repoMountId : undefined);
  const restoredBase = branches.listing?.branches.find(
    (item) => wideHashOf([item.name]) === savedBase,
  )?.name;
  const scope = opening?.["scope"];
  const restoringBranch = scope === "branch" || scope === "changeRequest";
  const savedRequest = opening?.["request"];
  const requestKey = opening?.["requestKey"];
  const restoredRequest = context?.changeRequests.find(
    (item) =>
      item.number === savedRequest &&
      (!requestKey || (item.url && wideHashOf([item.url]) === requestKey)),
  );
  const retryOpening = !restoringBranch
    ? undefined
    : (retryProject ??
      (scope === "branch"
        ? branches.retry
        : context?.hasRemote &&
            context.headBranch !== "HEAD" &&
            !context.hostKind &&
            !restoredRequest
          ? () => branch.read?.refresh("user-request")
          : undefined));
  const waiting =
    restoringBranch &&
    (retryOpening ||
      reading ||
      (repoMountId &&
        (scope === "branch" ? savedBase && !branches.listing : branch.state.kind !== "loaded")));
  const checkout = useCheckoutDiff(
    review,
    branch.change,
    cancelPendingOpen,
    waiting
      ? undefined
      : scope === "branch" && repoMountId
        ? { scope, sessionId, ...(restoredBase && { base: restoredBase }) }
        : scope === "changeRequest" && restoredRequest
          ? { scope, sessionId, changeRequestNumber: restoredRequest.number }
          : { scope: "changes", sessionId },
  );
  const { select, comparison, state, showNotes } = checkout;
  const diff = state.kind === "loaded" ? state.value : undefined;
  useEffect(() => {
    if (comparison && diff && checkout.isCurrent) history?.rememberScope(comparison, diff);
  }, [history, comparison, diff, checkout.isCurrent]);
  const showingRequest = comparison?.scope === "changeRequest";
  const [base, setBase] = useState<string>();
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
  const defaultRequest = showingRequest ? comparison.changeRequestNumber : newest?.number;
  const { value: picked, publish: setPicked } = useSubjectScopedState(
    session,
    showNotes && host.details && newest ? "notes" : undefined,
    () => defaultRequest,
  );
  const number = showNotes ? picked : defaultRequest;
  const request = host.details?.find((item) => item.number === number);
  const hosted: HostedReview | undefined = request && {
    ...review,
    request,
  };
  const sameRequest = showingRequest && comparison.changeRequestNumber === number;
  const patch = sameRequest ? diff : undefined;
  // The Notes tab can post without opening this request's patch. Pin its form independently.
  const { value: target, publish: pin } = useSubjectScopedState(
    session,
    request && String(request.number),
    () => request && reviewTarget(request, patch),
  );
  const requested = checkout.target;
  const anchor = requested?.comparison;
  const wrongAnchor = Boolean(
    requested &&
    anchor &&
    comparison &&
    diff &&
    !matchesNoteAnchor(
      diff,
      comparison,
      diff.files.find((file) => file.path === requested.path),
      { ...requested, comparison: anchor },
    ),
  );
  const wrongRequest =
    anchor?.scope === "changeRequest" &&
    "headCommitId" in anchor &&
    anchor.requestUrl !== diff?.requestUrl;
  const moved =
    request &&
    (target === undefined ||
      target.requestUrl !== request.url ||
      target.headCommitId !== request.headCommitId ||
      target.reviewContext.requestId !== request.reviewContext.requestId ||
      target.reviewContext.viewerId !== request.reviewContext.viewerId ||
      target.reviewContext.baseBranch !== request.reviewContext.baseBranch ||
      target.reviewContext.baseCommitId !== request.reviewContext.baseCommitId ||
      (patch !== undefined &&
        (patch.requestUrl !== request.url ||
          patch.headCommitId !== request.headCommitId ||
          patch.requestBaseCommitId !== request.reviewContext.baseCommitId ||
          patch.baseRef !== request.reviewContext.baseBranch ||
          wrongRequest)));
  const form = (showNotes || showingRequest) && target ? reviewForm(target) : undefined;
  const { value: draft, publish: revise } = useSubjectScopedState(session, form, () => ({
    summary: "",
    revision: "",
  }));
  function checked(outcome: RecoveredReview): void {
    record(outcome);
    if (form === reviewForm(outcome.request)) {
      revise({
        summary: outcome.response.summaryPosted ? "" : (outcome.request.body ?? ""),
        revision: outcome.request.clientIdempotencyKey,
      });
    }
  }
  const hasPendingReview = pendingReviews.some(
    (submission) => submission.request.requestUrl === target?.requestUrl,
  );
  const reviewingOlderCommit =
    sameRequest &&
    (comparison.commitId ?? comparison.range?.headCommitId) !== undefined &&
    (comparison.commitId ?? comparison.range?.headCommitId) !== request?.headCommitId;
  // Hosted thread lines refer to the request's full current diff. A single
  // commit or saved range can have a different parent even at the same tip.
  const canPlaceThreads = Boolean(
    sameRequest && patch && !moved && !comparison.commitId && !comparison.range,
  );
  const ready = sameRequest ? checkout.isCurrent : showNotes;
  const reason = moved
    ? `${words.name} moved on — reload`
    : !showNotes && branch.change && branch.change !== checkout.change
      ? "Tree changed — reload"
      : undefined;
  const visibleNotes = useMemo(() => {
    if (!comparison || !diff || !notes.length) return [];
    const files = new Map(diff.files.map((file) => [file.path, file]));
    return notes.filter((note) => matchesNoteAnchor(diff, comparison, files.get(note.path), note));
  }, [notes, comparison, diff]);
  const counts = useMemo(() => diff && diffChangeCounts(diff.files), [diff]);
  function openRequest(changeRequestNumber: number): void {
    select({ scope: "changeRequest", changeRequestNumber, sessionId });
  }
  function reload(): void {
    if (request) pin(reviewTarget(request));
    checkout.reload(showNotes ? number : undefined);
  }
  function openBranch(selected = base ?? restoredBase): void {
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
        {!showNotes && <span ref={setFoldSlot} />}
        {!showNotes && repoMountId && comparison?.scope === "branch" && context && (
          <BasePicker
            base={comparison.base ?? context.baseBranch}
            bridge={bridge}
            repoMountId={repoMountId}
            change={openBranch}
          />
        )}
        {(comparison || hosted) && (!showNotes || hosted) && (
          <HoverLabel textRole="description" text={reason}>
            <button type="button" className="meridian-clickable-word" onClick={reload}>
              {reason && "● "}Reload
            </button>
          </HoverLabel>
        )}
      </div>
      <div className="meridian-review__facts" data-notes={showNotes}>
        <ReviewRecovery
          review={review}
          submissions={pendingReviews}
          notes={notes}
          recovered={recovered}
          record={checked}
        />
        {moved && <div>{words.name} moved on — reload before submitting a review.</div>}
        {held.failed && (
          <InlineRefusal
            isQuiet
            code="review-notes-read"
            detail="Couldn't load notes"
            onTryAgain={held.retry}
          />
        )}
        {held.ready &&
          Array.from(held.edits.values(), ({ original }) =>
            notes.some((note) => note.noteId === original.noteId) ? null : (
              <HeldNote key={original.noteId} review={review} note={original} removed />
            ),
          )}
        {!comparison && !showNotes && retryOpening && (
          <div>
            <AnnouncedLine
              element="span"
              politeness="assertive"
              words="Couldn't restore the comparison"
            />{" "}
            <TryAgainButton onPress={retryOpening} />
          </div>
        )}
        {!showNotes && wrongAnchor && (
          <AnnouncedLine
            element="div"
            politeness="polite"
            words="This note belongs to an earlier version of the file."
          />
        )}
        {host.failed && (
          <div>
            <AnnouncedLine
              element="span"
              politeness="assertive"
              words={`Couldn't load ${words.name.toLowerCase()}`}
            />{" "}
            <TryAgainButton onPress={host.retry} />
          </div>
        )}
        {checkout.refreshFailed && !showNotes && (
          <div>
            <AnnouncedLine
              element="span"
              politeness="assertive"
              words="Couldn't load changes"
              attempt={checkout.refreshFailed}
            />{" "}
            <TryAgainButton onPress={checkout.retry} />
          </div>
        )}
        {(showNotes || showingRequest) && (requests.length > 1 || (newest && !request)) && (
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
            {comparison.scope !== "changes" && diff?.commits && (
              <CommitPicker
                commits={diff.commits}
                selected={comparison.commitId}
                range={comparison.range}
                change={(commit) => {
                  if (comparison.range || comparison.commitId !== commit?.commitId) {
                    const whole = selectAllCommits(comparison);
                    if (whole.scope !== "changes")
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
              <HeldNote
                key={note.noteId}
                note={note}
                review={review}
                jump={(heldNote) => checkout.openNote(heldNote, base ?? restoredBase)}
              />
            ))}
            {held.ready && !pendingReviews.some((entry) => entry.noteIds.length > 0) && (
              <SteerWithNotes review={review} />
            )}
          </>
        ) : (
          showingRequest &&
          hosted && (
            <HostedRequest
              key={hosted.request.url}
              review={hosted}
              kind={kind}
              diff={canPlaceThreads ? diff : undefined}
              jump={(line) => select(comparison, line)}
            />
          )
        )}
        {(showNotes || showingRequest) && hosted?.request.state === "open" && target && (
          <ReviewSend
            key={JSON.stringify([sessionId, form, draft.revision])}
            initialSummary={draft.summary}
            awaitingConfirmation={hasPendingReview}
            review={hosted}
            kind={kind}
            target={target}
            enabled={held.ready && !held.edits.size && !host.failed && !moved && ready}
            olderCommit={reviewingOlderCommit}
            posted={() => openRequest(hosted.request.number)}
          />
        )}
      </div>
      {!showNotes &&
        !comparison &&
        waiting &&
        !retryOpening &&
        (!repoMountId || branch.state.kind === "loaded") && (
          <div className="meridian-diff-pane__empty-state">
            <LoadingNotice clock={clock} placement="block" title="Loading…" />
          </div>
        )}
      {!showNotes && comparison && (
        <ComparisonChanges
          view={view}
          source={comparison}
          foldSlot={foldSlot}
          state={state}
          readAgain={checkout.retry}
          empty="nothing to review"
          review={{
            session: review,
            comparison,
            notes: visibleNotes,
            hosted: canPlaceThreads ? hosted : undefined,
            filePath: checkout.filePath,
            fileVisit: checkout.fileVisit,
            cancelPendingOpen,
            reload,
            target:
              wrongAnchor || (checkout.target?.threadId && !canPlaceThreads)
                ? undefined
                : checkout.target,
          }}
        />
      )}
      {repoMountId && (
        <ShipStrip
          key={JSON.stringify([sessionId, repoMountId])}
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

function reviewForm(target: ReviewTarget): string {
  return JSON.stringify([
    target.requestUrl,
    target.reviewContext.requestId,
    target.reviewContext.viewerId,
  ]);
}

function reviewTarget(request: HostedReview["request"], patch?: DiffModel): ReviewTarget {
  return {
    changeRequestNumber: request.number,
    reviewContext: request.reviewContext,
    requestUrl: patch?.requestUrl ?? request.url,
    headCommitId: patch?.headCommitId ?? request.headCommitId,
  };
}
