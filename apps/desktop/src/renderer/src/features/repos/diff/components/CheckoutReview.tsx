import "./CheckoutReview.css";
import { useEffect, useMemo, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { UnsentText } from "#renderer/components/UnsentText/UnsentText.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { requestRepository, requestWords } from "#renderer/lib/change-request.js";
import {
  resolveReviewOpening,
  reviewMountId,
} from "#renderer/services/daemon/session/review-opening.js";
import { useBranchList } from "#renderer/services/daemon/hooks/useBranchList.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useRequestLinks } from "#renderer/services/daemon/session/hooks/useRequestLinks.js";
import { draftKey, useReviewAttempts } from "../hooks/useHostedDraft.js";
import { useReviewRequests } from "../hooks/useReviewRequests.js";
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
import { useSessionPartition } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { canEditSession } from "#renderer/store/session/directory/state.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { BasePicker } from "#renderer/components/BasePicker/BasePicker.js";
import { ShipStrip } from "../../acts/components/ShipStrip.js";
import { useBranchContext } from "#renderer/services/daemon/session/hooks/useBranchContext.js";
import { useCheckoutDiff } from "../hooks/useCheckoutDiff.js";
import { useCatalogPath } from "../hooks/useCatalogPath.js";
import { type DiffModel, fileCount } from "../model.js";
import {
  matchesNoteAnchor,
  type HostedReview,
  type ReviewSession,
  type ReviewTarget,
} from "../review.js";
import { CommitPicker } from "./CommitPicker.js";
import { ComparisonChanges } from "./ComparisonChanges.js";
import { HeldNote } from "./HeldNote.js";
import { HostingLink } from "./HostingLink.js";
import { LinkedSessions } from "./LinkedSessions.js";
import { HostedRequest } from "./HostedRequest.js";
import { RequestPicker } from "./RequestPicker.js";
import { RequestPreferences } from "./RequestPreferences.js";
import { MergeActions } from "./MergeActions.js";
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
  const repoMountId = reviewMountId(entry, project);
  const runs = useSessionPartition(session, "run");
  const isLive =
    entry?.workStartedAt !== undefined ||
    Object.values(runs).some((run) => {
      const current = run.state === undefined ? undefined : readRunState(run.state);
      return current !== undefined && isLiveRunState(current);
    });
  const held = useReviewNotes(session, bridge);
  const canEdit = !!entry && canEditSession(entry);
  const review: ReviewSession = { bridge, session, sessionId, isLive, held, canEdit };
  const restored =
    view.restoredReview?.repoMountId === repoMountId ? view.restoredReview : undefined;
  const branch = useBranchContext(
    bridge,
    session,
    sessionId,
    Boolean(repoMountId),
    restored?.takeContext,
  );
  const context = branch.state.kind === "loaded" ? branch.state.value : undefined;
  const { notes, pendingReviews } = held;
  const { value: recovered, publish: record } = useSubjectScopedState<RecoveredReview | undefined>(
    session,
    sessionId,
    () => undefined,
  );
  const cancelPendingOpen = (): void => paneRequests.cancelFileOpen(sessionId);
  const [base, setBase] = useState<string>();
  const branches = useBranchList(bridge, repoMountId, restored?.takeBranches, branch.change);
  const relationships = useRequestLinks(
    bridge,
    session,
    sessionId,
    Boolean(repoMountId),
    restored?.takeLinks,
  );
  const { links } = relationships;
  const [linking, setLinking] = useState(false);
  const scope = opening?.["scope"];
  const restoringBranch = scope === "branch" || scope === "changeRequest";
  const {
    restoredBase: selectedBase,
    comparison: openingComparison,
    missingHost,
    request: restoredRequest,
  } = useMemo(
    () =>
      resolveReviewOpening(sessionId, opening, repoMountId, branches.listing, context, links, base),
    [sessionId, opening, repoMountId, branches.listing, context, links, base],
  );
  const needsOpening = restoringBranch && !restoredRequest;
  const retryOpening = !needsOpening
    ? undefined
    : (retryProject ??
      (scope === "changeRequest" ? relationships.retry : undefined) ??
      (scope === "branch" ? branches.retry : undefined) ??
      (missingHost || branch.state.kind === "failed"
        ? () => branch.read?.refresh("user-request")
        : undefined));
  const waiting =
    needsOpening &&
    (retryOpening ||
      reading ||
      (repoMountId &&
        ((scope === "branch" && !branches.listing) ||
          (scope === "changeRequest" && !links) ||
          !context)));
  const checkout = useCheckoutDiff(
    review,
    branch.change,
    cancelPendingOpen,
    waiting ? undefined : openingComparison,
    restoredRequest,
    view.restoredReview,
    Boolean(view.restoredReview && !restored && !reading && !retryProject),
  );
  const { select, comparison, state, showNotes } = checkout;
  const diff = state.kind === "loaded" ? state.value : undefined;
  useEffect(() => {
    if (comparison && (comparison.scope === "changeRequest" || (diff && checkout.isCurrent)))
      history?.rememberScope(comparison, diff);
  }, [history, comparison, diff, checkout.isCurrent]);
  const showingRequest = comparison?.scope === "changeRequest";
  const showingBranch = comparison?.scope === "branch";
  const showBasePicker =
    !showNotes && !!repoMountId && showingBranch && !!context && !!selectedBase;
  const noOtherBranch = context && branches.listing && !selectedBase;
  const branchCount =
    (showingBranch ? diff?.commits?.count : undefined) ??
    (selectedBase === context?.baseBranch ? context?.aheadOfBase : undefined);
  const choices = useReviewRequests(
    review,
    checkout,
    context,
    restoredRequest,
    relationships,
    repoMountId,
  );
  const { host, hosted: readingRequest, selected, count, link } = choices;
  const request = readingRequest?.request;
  const kind = selected?.hostKind ?? choices.branchKind;
  const words = requestWords(kind);
  const sameRequest = showingRequest && comparison.requestUrl === selected?.url;
  const patch = sameRequest ? diff : undefined;
  // The Notes tab can post without opening this request's patch. Pin its form independently.
  const { value: target, publish: pin } = useSubjectScopedState(
    session,
    showingRequest || showNotes ? selected?.url : undefined,
    () => request && reviewTarget(request, patch),
  );
  // Keep the reviewed account and head pinned across an interruption in host reads.
  useEffect(() => {
    if (!target && request) pin(reviewTarget(request, patch));
  }, [target, request, patch, pin]);
  const requested = checkout.target;
  const anchor = requested?.comparison;
  const lookup = useCatalogPath(diff, anchor ? requested?.path : undefined);
  const wrongAnchor = Boolean(
    !lookup.pending &&
    !lookup.failure &&
    requested &&
    anchor &&
    comparison &&
    diff &&
    !matchesNoteAnchor(diff, comparison, lookup.file, { ...requested, comparison: anchor }),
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
  const outdated =
    request &&
    notes.filter(
      ({ comparison: anchor, stranded }) =>
        "headCommitId" in anchor &&
        anchor.requestUrl === request.url &&
        (stranded || anchor.headCommitId !== request.headCommitId),
    ).length;
  const attempts = useReviewAttempts(session);
  const hasPendingReview =
    attempts.some((attempt) => attempt.request.requestUrl === target?.requestUrl) ||
    pendingReviews.some((submission) => submission.request.requestUrl === target?.requestUrl);
  const reviewingOlderCommit =
    sameRequest &&
    (comparison.commitId ?? comparison.range?.headCommitId) !== undefined &&
    (comparison.commitId ?? comparison.range?.headCommitId) !== request?.headCommitId;
  // Hosted thread lines refer to the request's full current diff. A single
  // commit or saved range can have a different parent even at the same tip.
  const canPlaceThreads = Boolean(
    sameRequest && patch && !moved && !checkout.stale && !comparison.commitId && !comparison.range,
  );
  const ready = sameRequest ? checkout.isCurrent : showNotes;
  const current = !!host.readAt && !host.failed && !moved;
  const hosted =
    readingRequest && !current
      ? { ...readingRequest, writable: false, canEdit: false }
      : readingRequest;
  const requestKey =
    request && JSON.stringify([request.url, request.headCommitId, request.reviewContext]);
  const canStartDraft =
    current &&
    !reviewingOlderCommit &&
    !checkout.stale &&
    (checkout.isCurrent || state.kind === "failed");
  const reason =
    moved || (!showNotes && showingRequest && checkout.stale)
      ? `${words.name} moved on — reload`
      : !showNotes && (checkout.stale || (branch.change && branch.change !== checkout.change))
        ? "Tree changed — reload"
        : undefined;
  const reloadTitle =
    branch.mode === "slowTick"
      ? [reason, "Checked every few minutes on this repo"].filter(Boolean).join(" · ")
      : reason;
  const counts = diff?.totals;
  function refresh(): void {
    relationships.refresh();
    branch.read?.refresh("user-request");
  }
  function reload(): void {
    if (request) pin(reviewTarget(request));
    if (!showNotes && showingBranch && selectedBase && selectedBase !== comparison.base) {
      openBranch();
      return;
    }
    checkout.reload(showNotes ? selected : undefined);
  }
  function openBranch(selected = selectedBase): void {
    if (selected === undefined) return;
    setLinking(false);
    setBase(selected);
    select({ scope: "branch", sessionId, base: selected });
  }
  return (
    <div className="meridian-diff-pane meridian-review">
      <div className="meridian-review__line meridian-review__tabs">
        <button
          type="button"
          className="meridian-diff-pane__toggle"
          aria-pressed={!showNotes && comparison?.scope === "changes"}
          onClick={() => {
            setLinking(false);
            select({ scope: "changes", sessionId });
          }}
        >
          Changes{" "}
          {context?.uncommittedFileCount ??
            (comparison?.scope === "changes" ? diff && fileCount(diff) : "")}
        </button>
        {repoMountId && (
          <>
            <button
              type="button"
              className="meridian-diff-pane__toggle"
              disabled={!selectedBase}
              aria-pressed={!showNotes && showingBranch}
              onClick={() => openBranch()}
            >
              {noOtherBranch ? "No other branches" : <>Branch {branchCount}</>}
            </button>
            <button
              type="button"
              className="meridian-diff-pane__toggle"
              disabled={!selected && !canEdit}
              aria-pressed={!showNotes && showingRequest}
              onClick={() => {
                if (selected) checkout.openRequest(selected);
                else setLinking(true);
              }}
            >
              {!selected
                ? canEdit
                  ? "Link request…"
                  : `No ${words.name.toLowerCase()} yet`
                : count > 1
                  ? choices.mixed
                    ? `PRs & MRs ${count}`
                    : `${words.short}s ${count}`
                  : `${words.name} ${words.prefix}${selected.number}`}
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
        {showBasePicker && (
          <BasePicker
            base={diff?.baseRef ?? comparison.base ?? selectedBase}
            initial={selectedBase}
            head={context.headBranch}
            listing={branches.listing}
            locale={branches.locale}
            failed={branches.failed}
            retry={branches.retry}
            onOpenChange={(open) => {
              if (open) branches.refresh();
            }}
            change={openBranch}
          />
        )}
        {(comparison || hosted) && (!showNotes || hosted) && (
          <HoverLabel textRole="description" text={reloadTitle}>
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={reload}
              disabled={!showNotes && showingBranch && !selectedBase}
            >
              {reason && "● "}Reload
            </button>
          </HoverLabel>
        )}
      </div>
      <div className="meridian-review__facts" data-notes={showNotes}>
        <UnsentText edits={temporaryInput(session.heldValues).recovery} />
        <ReviewRecovery
          review={review}
          submissions={pendingReviews}
          notes={notes}
          recovered={recovered}
          record={record}
          attempts={attempts}
        />
        {moved && <div>{reason} before submitting a review</div>}
        {!showNotes && !!outdated && (
          <button className="meridian-clickable-word" type="button" onClick={checkout.openNotes}>
            {outdated} {outdated === 1 ? "note" : "notes"} on an earlier version · Review notes
          </button>
        )}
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
        {!showBasePicker && branches.failed && (comparison || !retryOpening) && (
          <CatalogFailure words="Couldn't load branch list" retry={branches.retry} />
        )}
        {!showNotes && lookup.failure && (
          <InlineRefusal {...lookup.failure} onTryAgain={checkout.retryLost ?? lookup.retry} />
        )}
        {!showNotes && wrongAnchor && (
          <AnnouncedLine
            element="div"
            politeness="polite"
            words="Note refers to an earlier file version"
          />
        )}
        {choices.retryBranch && (
          <InlineRefusal
            isQuiet
            code="branch-requests"
            detail="Couldn't load requests on this branch"
            onTryAgain={choices.retryBranch}
          />
        )}
        {host.failed && (
          <div>
            <AnnouncedLine
              element="span"
              politeness="assertive"
              words={`Couldn't load ${words.name.toLowerCase()}`}
            />{" "}
            {host.retry && <TryAgainButton onPress={host.retry} />}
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
        {relationships.failed && (
          <InlineRefusal
            isQuiet
            code="request-links"
            detail="Couldn't load linked requests"
            onTryAgain={relationships.retry}
          />
        )}
        {repoMountId && (showNotes || showingRequest || linking) && (
          <RequestPicker
            review={review}
            choices={choices}
            links={links}
            linking={linking}
            setLinking={setLinking}
            refresh={relationships.refresh}
          />
        )}
        {(showNotes || showingRequest) &&
          selected &&
          !request &&
          (host.failed || host.received) && (
            <HostingLink
              label={`Open ${words.prefix}${selected.number} on ${words.service}`}
              url={selected.url}
            />
          )}
        {(showNotes || showingRequest) &&
          selected &&
          !host.failed &&
          !request &&
          (host.received ? (
            <div>{words.name} unavailable</div>
          ) : (
            <LoadingNotice clock={clock} title="Loading…" />
          ))}
        {(showNotes || showingRequest) && canEdit && selected && links && (
          <RequestPreferences
            key={selected.url}
            review={review}
            request={selected}
            link={link}
            detail={
              !host.failed &&
              host.readAt &&
              request &&
              target &&
              draftKey(target) === draftKey(request)
                ? request
                : undefined
            }
            refresh={relationships.refresh}
          />
        )}
        {!showNotes && comparison && (
          <div className="meridian-review__line">
            {diff && counts && (
              <span>
                {(!showingRequest ||
                  !request ||
                  request.headBranch !== diff.headRef ||
                  request.reviewContext.baseBranch !== diff.baseRef) && (
                  <>
                    <bdi>{diff.headRef}</bdi> → <bdi>{diff.baseRef}</bdi> ·{" "}
                  </>
                )}
                {fileCount(diff)} {fileCount(diff) === 1 ? "file" : "files"}
                {" · "}
                <span className="meridian-review__added">+{counts.insertions}</span>{" "}
                <span className="meridian-review__removed">−{counts.deletions}</span>
              </span>
            )}
            {comparison.scope !== "changes" && diff?.commits && (
              <CommitPicker
                session={session}
                commits={diff.commits}
                picked={checkout.picked}
                retry={checkout.retryLost ?? checkout.retry}
                selected={comparison.commitId}
                range={comparison.range}
                change={checkout.pickCommit}
              />
            )}
          </div>
        )}
        {showNotes ? (
          <>
            {held.ready && notes.length === 0 && <div>No held notes</div>}
            {notes.map((note) => {
              const identity = choices.forNote(note);
              const anchor = note.comparison;
              return (
                <div key={note.noteId}>
                  {identity ? (
                    <bdi>
                      {requestRepository(identity)} · {requestWords(identity.hostKind).prefix}
                      {identity.number}
                    </bdi>
                  ) : (
                    "headCommitId" in anchor && anchor.requestUrl && <bdi>{anchor.requestUrl}</bdi>
                  )}
                  <HeldNote
                    note={note}
                    review={review}
                    {...((anchor.scope !== "branch" || selectedBase) && {
                      jump: () => checkout.openNote(note, selectedBase, identity),
                    })}
                  />
                </div>
              );
            })}
            {canEdit &&
              held.ready &&
              !attempts.some((attempt) => attempt.notes.length > 0) &&
              !pendingReviews.some((entry) => entry.noteIds.length > 0) && (
                <SteerWithNotes review={review} />
              )}
          </>
        ) : (
          showingRequest &&
          hosted && (
            <HostedRequest
              key={requestKey}
              current={current}
              review={hosted}
              diff={canPlaceThreads ? diff : undefined}
              retryLost={checkout.retryLost}
              jump={(line) => select(comparison, line)}
            />
          )
        )}
        {!showNotes && showingRequest && selected && (
          <LinkedSessions
            key={selected.url}
            review={{
              ...review,
              identity: selected,
              request: canStartDraft ? request : undefined,
              revision: links,
            }}
            reload={
              request && !host.failed && (moved || reviewingOlderCommit || checkout.stale)
                ? reload
                : undefined
            }
          />
        )}
        {!showNotes && showingRequest && !selected && (
          <HostingLink label="Open request in browser" url={comparison.requestUrl} />
        )}
        {!showNotes && showingRequest && hosted && (
          <MergeActions
            key={requestKey}
            review={hosted}
            readAt={host.readAt}
            reload={reload}
            target={hosted.writable && canPlaceThreads && ready ? target : undefined}
            refresh={refresh}
          />
        )}
        {(showNotes || showingRequest) &&
          hosted?.writable &&
          hosted.request.state === "open" &&
          target &&
          draftKey(target) === draftKey(hosted.request) && (
            <ReviewSend
              key={JSON.stringify([
                sessionId,
                draftKey(target),
                recovered && draftKey(recovered.request) === draftKey(target)
                  ? recovered.request.clientIdempotencyKey
                  : undefined,
              ])}
              awaitingConfirmation={hasPendingReview}
              review={hosted}
              target={target}
              enabled={held.ready && !held.edits.size && !host.failed && !moved && ready}
              olderCommit={reviewingOlderCommit}
              posted={() => checkout.openRequest(hosted.identity)}
            />
          )}
      </div>
      {!showNotes &&
        !comparison &&
        waiting &&
        !retryOpening &&
        !(scope === "branch" && branches.failed) &&
        (!repoMountId || branch.state.kind === "loaded") && (
          <div className="meridian-diff-pane__empty-state">
            <LoadingNotice clock={clock} placement="block" title="Loading…" />
          </div>
        )}
      {comparison && (!showNotes || diff) && (
        <ComparisonChanges
          paused={showNotes}
          view={view}
          source={comparison}
          foldSlot={foldSlot}
          state={state}
          readAgain={checkout.retry}
          empty={(model) =>
            comparison.scope === "changes"
              ? "No uncommitted changes"
              : comparison.commitId
                ? "No changes in this commit"
                : comparison.scope === "changeRequest"
                  ? `No changes in this ${words.name.toLowerCase()}`
                  : `No changes against ${model.baseRef}`
          }
          review={{
            session: review,
            comparison,
            notes,
            hosted: canPlaceThreads ? hosted : undefined,
            filePath: checkout.filePath,
            fileVisit: checkout.fileVisit,
            requested,
            ordinal: lookup.ordinal,
            checking: !!lookup.pending || !!lookup.failure,
            cancelPendingOpen,
            reload: checkout.retryLost ?? reload,
            target:
              lookup.pending ||
              lookup.failure ||
              wrongAnchor ||
              (checkout.target?.threadId && !canPlaceThreads)
                ? undefined
                : checkout.target,
          }}
        />
      )}
      {canEdit && repoMountId && entry?.shape === "project" && (
        <ShipStrip
          key={JSON.stringify([sessionId, repoMountId, entry.worktreeName])}
          session={session}
          worktreeName={entry.worktreeName}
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

function reviewTarget(request: HostedReview["request"], patch?: DiffModel): ReviewTarget {
  return {
    changeRequestNumber: request.number,
    reviewContext: request.reviewContext,
    requestUrl: patch?.requestUrl ?? request.url,
    headCommitId: patch?.headCommitId ?? request.headCommitId,
  };
}
