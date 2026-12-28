import { useSyncExternalStore } from "react";
import {
  GIT_REVIEW_NOT_FOUND_CODE,
  type GitReviewSubmitRequest,
  type GitReviewSubmitResponse,
  type ReviewResolution,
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
export function useHostedDraft(session: SessionStore, key: string) {
  const drafts = hostedDrafts(session);
  const current = useSyncExternalStore(drafts.subscribe, () => drafts.words.get(key));
  return {
    body: current,
    write: (next: string | undefined) => {
      if (drafts.words.get(key) === current) drafts.write(key, next);
    },
  };
}

/** An interrupted answer belongs to the session, including after closing and reopening Review. */
export function useReviewAttempts(session: SessionStore) {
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
  if (current === undefined || current === request.body)
    drafts.write(key, posted ? undefined : request.body);
  drafts.finish(request);
}

function hostedDrafts(session: SessionStore): HostedDrafts {
  return session.heldValues.valueOf(DRAFTS, () => {
    const drafts = new HostedDrafts();
    temporaryInput(session.heldValues).edits.push(() => [...drafts.words.values()].filter(Boolean));
    return drafts;
  });
}

class HostedDrafts {
  #attempts: readonly (ReviewAttempt & { readonly interrupted: boolean })[] = [];
  public readonly words = new Map<string, string>();
  readonly #changes = new Emitter<void>("hosted review drafts");
  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);

  public readonly snapshot = () => this.#attempts;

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

  public write(key: string, next: string | undefined): void {
    if (this.words.get(key) === next) return;
    if (next === undefined) this.words.delete(key);
    else this.words.set(key, next);
    this.#changes.emit();
  }
}
