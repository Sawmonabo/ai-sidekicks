import { useSyncExternalStore } from "react";
import type { GitReviewSubmitRequest } from "@ai-sidekicks/contracts/git/hosting";
import { Emitter } from "#renderer/lib/emitter.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { HostedReview, ReviewTarget } from "../review.js";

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
export function recoverSummary(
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
}

function hostedDrafts(session: SessionStore): HostedDrafts {
  return session.heldValues.valueOf(DRAFTS, () => {
    const drafts = new HostedDrafts();
    temporaryInput(session.heldValues).edits.push(() => {
      for (const words of drafts.words.values()) if (words) return true;
      return false;
    });
    return drafts;
  });
}

class HostedDrafts {
  public readonly words = new Map<string, string>();
  readonly #changes = new Emitter<void>("hosted review drafts");
  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);

  public write(key: string, next: string | undefined): void {
    if (this.words.get(key) === next) return;
    if (next === undefined) this.words.delete(key);
    else this.words.set(key, next);
    this.#changes.emit();
  }
}
