import { useSyncExternalStore } from "react";
import {
  GIT_REVIEW_NOT_FOUND_CODE,
  type GitReviewSubmitRequest,
  type GitReviewSubmitResponse,
  type GitReviewThreadReplyResponse,
  type ReviewResolution,
  type ReviewThread,
} from "@ai-sidekicks/contracts/git/hosting";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { connectionPreventedSend } from "#renderer/lib/code-words.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { answerLost, callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { HostedReview, ReviewSession, ReviewTarget } from "../review.js";

/** Retain the original note locations even if a subscription retires the posted versions. */
export interface ReviewAttempt {
  readonly request: GitReviewSubmitRequest;
  readonly notes: readonly ReviewNote[];
  /** Only an original submission may be retried. Receipt checks never grant permission to post. */
  readonly submission?: { readonly viewer: string; readonly verdictLabel: string };
}

const DRAFTS = new HeldValueKey<HostedDrafts>();

/** Unsent summaries and replies stay with the session even when a thread moves off a line. */
export function useHostedDraft(
  review: HostedReview,
  thread?: ReviewThread,
): {
  readonly key: string;
  readonly body: string | undefined;
  readonly sending: boolean;
  readonly write: (next: string | undefined) => void;
  readonly sendReply: (send: (reply: ReplyAttempt) => ReplyResult) => ReplyResult;
} {
  const { session, request } = review;
  const key = draftKey(request, thread?.threadId);
  const drafts = hostedDrafts(session);
  const current = useSyncExternalStore(drafts.subscribe, () => drafts.words.get(key));
  const label = [
    thread ? "Reply" : "Review summary",
    thread?.path,
    request.url,
    request.viewerLogin,
  ]
    .filter(Boolean)
    .join(" · ");
  return {
    key,
    body: current?.body,
    sending: current?.sending === true,
    write: (next: string | undefined) => {
      if (!current?.sending && drafts.words.get(key) === current)
        drafts.write(key, next === undefined ? undefined : { ...current, label, body: next });
    },
    sendReply: async (send) => {
      if (
        !thread ||
        !review.writable ||
        !current?.body.trim() ||
        current.sending ||
        drafts.words.get(key) !== current
      )
        return inProgress();
      // Preserve the original reply anchor through an uncertain result and a remount.
      const { body, attempt } = current;
      const afterCommentId =
        attempt?.body === body
          ? attempt.afterCommentId
          : (thread.comments.at(-1) ?? thread.comments[0]).commentId;
      const pending = { ...current, attempt: { body, afterCommentId }, sending: true };
      drafts.write(key, pending);
      const result = await send(pending.attempt);
      if (drafts.words.get(key) === pending)
        drafts.write(key, result.status === "served" ? undefined : { ...pending, sending: false });
      return result;
    },
  };
}

/** An interrupted answer belongs to the session, including after closing and reopening Review. */
export function useReviewAttempts(session: SessionStore): readonly TrackedAttempt[] {
  const drafts = hostedDrafts(session);
  return useSyncExternalStore(drafts.subscribe, drafts.snapshot);
}

/** A retry sends exactly the input whose key the daemon checks against publication receipts. */
export async function submitReview(
  review: ReviewSession,
  attempt: ReviewAttempt,
): Promise<DaemonReply<GitReviewSubmitResponse>> {
  const { request } = attempt;
  const drafts = hostedDrafts(review.session);
  const prior = drafts.find(request);
  if (!attempt.submission || (prior && (!prior.interrupted || prior !== attempt)))
    return inProgress();
  drafts.track(attempt, false);
  const reply = await callDaemon(review.bridge, "git.review.submit", request);
  if (reply.status === "served") {
    recoverSummary(review.session, request, reply.value.summaryPosted);
    return reply;
  }
  if (!prior && connectionPreventedSend(reply.refusal.code, reply.refusal.reason)) {
    drafts.finish(request);
    return reply;
  }
  // A host refusal can follow a partial write. A failed lookup cannot disprove that write.
  const checked = await readReceipt(review, attempt);
  return checked.status === "refused" &&
    checked.refusal.code === GIT_REVIEW_NOT_FOUND_CODE &&
    !answerLost(reply)
    ? reply
    : checked;
}

/** Claim the key before checking. A live frame can drop a restored receipt before the reply. */
export async function checkReview(
  review: ReviewSession,
  attempt: ReviewAttempt,
  resolution?: ReviewResolution,
): Promise<DaemonReply<GitReviewSubmitResponse>> {
  const drafts = hostedDrafts(review.session);
  const prior = drafts.find(attempt.request);
  if (
    prior &&
    (!prior.interrupted ||
      prior.request.clientIdempotencyKey !== attempt.request.clientIdempotencyKey)
  )
    return inProgress();
  drafts.track(attempt, false);
  return readReceipt(review, attempt, resolution);
}

/** Never carry submitted or pending words over to a different review account. */
export function draftKey(
  request: ReviewTarget | HostedReview["request"],
  threadId?: string,
): string {
  return JSON.stringify([
    "requestUrl" in request ? request.requestUrl : request.url,
    request.reviewContext.requestId,
    request.reviewContext.viewerId,
    threadId,
  ]);
}

interface ReplyAttempt {
  readonly body: string;
  readonly afterCommentId: ReviewThread["comments"][number]["commentId"];
}

type ReplyResult = Promise<DaemonReply<GitReviewThreadReplyResponse>>;

function inProgress(): DaemonReply<never> {
  return {
    status: "refused",
    refusal: refuse("review", "review-pending", "Check the previous review before posting again"),
  };
}

/** Resolve only a confirmed result or a successful search that found neither receipt nor result. */
async function readReceipt(
  review: ReviewSession,
  attempt: ReviewAttempt,
  resolution?: ReviewResolution,
): Promise<DaemonReply<GitReviewSubmitResponse>> {
  const { request } = attempt;
  const reply = await callDaemon(review.bridge, "git.review.recover", {
    sessionId: request.sessionId,
    clientIdempotencyKey: request.clientIdempotencyKey,
    ...(resolution === undefined ? {} : { resolution }),
  });
  if (reply.status === "served") recoverSummary(review.session, request, reply.value.summaryPosted);
  else if (reply.refusal.code === GIT_REVIEW_NOT_FOUND_CODE)
    recoverSummary(review.session, request, false);
  else hostedDrafts(review.session).track(attempt, true);
  return reply;
}

/** Recovery can complete while another request is on screen. */
function recoverSummary(
  session: SessionStore,
  request: GitReviewSubmitRequest,
  posted: boolean,
): void {
  const drafts = hostedDrafts(session);
  const key = draftKey(request);
  const current = drafts.words.get(key);
  // A second window may have started a new summary before the host confirmed this one.
  if (posted && current?.body === request.body) drafts.write(key, undefined);
  else if (!posted && current === undefined && request.body)
    drafts.write(key, {
      body: request.body,
      label: [
        "Review summary",
        request.requestUrl,
        drafts.find(request)?.submission?.viewer ?? request.reviewContext.viewerId,
      ].join(" · "),
    });
  drafts.finish(request);
}

function hostedDrafts(session: SessionStore): HostedDrafts {
  return session.heldValues.valueOf(DRAFTS, () => {
    const drafts = new HostedDrafts();
    temporaryInput(session.heldValues).recovery.register(drafts.unsent, drafts.subscribe);
    return drafts;
  });
}

interface HostedDraft {
  readonly body: string;
  readonly label: string;
  readonly sending?: boolean;
  readonly attempt?: ReplyAttempt;
}

type TrackedAttempt = ReviewAttempt & { readonly interrupted: boolean };

class HostedDrafts {
  #attempts: readonly TrackedAttempt[] = [];
  public readonly words = new Map<string, HostedDraft>();
  readonly #changes = new Emitter<void>("hosted review drafts");
  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);

  public readonly snapshot = () => this.#attempts;
  public readonly unsent = () =>
    [...this.words].flatMap(([key, draft]) => {
      if (!draft.body) return [];
      const blocked = () =>
        draft.sending || this.#attempts.some(({ request }) => draftKey(request) === key);
      return [
        {
          text: draft.body,
          label: draft.label,
          ...(!blocked() && {
            discard: () => {
              if (this.words.get(key) === draft && !blocked()) this.write(key, undefined);
            },
          }),
        },
      ];
    });

  public find(request: GitReviewSubmitRequest) {
    return this.#attempts.find((item) => item.request.requestUrl === request.requestUrl);
  }

  public track(attempt: ReviewAttempt, interrupted: boolean): void {
    this.#attempts = [
      ...this.#attempts.filter((item) => item.request.requestUrl !== attempt.request.requestUrl),
      { ...attempt, interrupted },
    ];
    this.#changes.emit();
  }

  public finish(request: GitReviewSubmitRequest): void {
    const next = this.#attempts.filter(
      (item) => item.request.clientIdempotencyKey !== request.clientIdempotencyKey,
    );
    if (next.length === this.#attempts.length) return;
    this.#attempts = next;
    this.#changes.emit();
  }

  public write(key: string, next: HostedDraft | undefined): void {
    if (this.words.get(key) === next) return;
    if (next === undefined) this.words.delete(key);
    else this.words.set(key, next);
    this.#changes.emit();
  }
}
