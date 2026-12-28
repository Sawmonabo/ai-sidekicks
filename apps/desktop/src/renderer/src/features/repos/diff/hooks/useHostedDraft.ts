import { useSyncExternalStore } from "react";
import type {
  GitReviewSubmitRequest,
  GitReviewSubmitResponse,
  ReviewResolution,
} from "@ai-sidekicks/contracts/git/hosting";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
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
  readonly viewer: string;
  readonly verdictLabel: string;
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
  const prior = drafts.snapshot().find((item) => item.request.requestUrl === request.requestUrl);
  if (prior && (!prior.interrupted || prior !== attempt))
    return {
      status: "refused",
      refusal: refuse("review", "review-pending", "Check the previous review before posting again"),
    };
  drafts.track(attempt, false);
  const reply = await callDaemon(review.bridge, "git.review.submit", request);
  // A refused retry may have reached a receipt that is still pending.
  if (answerLost(reply) || (prior && reply.status === "refused")) {
    const checked = await checkReview(review, request);
    if (checked.status === "served") return checked;
    if (answerLost(reply) || answerLost(checked)) {
      drafts.track(attempt, true);
      return checked;
    }
  }
  if (reply.status === "served") recoverSummary(review.session, request, reply.value.summaryPosted);
  else drafts.finish(request);
  return reply;
}

/** Checking the receipt never submits another review. Settle even if the pane already closed. */
export async function checkReview(
  review: ReviewSession,
  request: GitReviewSubmitRequest,
  resolution?: ReviewResolution,
): Promise<DaemonReply<GitReviewSubmitResponse>> {
  const reply = await callDaemon(review.bridge, "git.review.recover", {
    sessionId: request.sessionId,
    clientIdempotencyKey: request.clientIdempotencyKey,
    ...(resolution === undefined ? {} : { resolution }),
  });
  if (reply.status === "served") recoverSummary(review.session, request, reply.value.summaryPosted);
  return reply;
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
