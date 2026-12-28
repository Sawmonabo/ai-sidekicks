import { useSyncExternalStore } from "react";
import { Emitter } from "#renderer/lib/emitter.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { HostedReview, ReviewTarget } from "../review.js";

const DRAFTS = new HeldValueKey<HostedDrafts>();

/** Unsent summaries and replies stay with the session even when a thread moves off a line. */
export function useHostedDraft(session: SessionStore, key: string) {
  const drafts = session.heldValues.valueOf(DRAFTS, () => new HostedDrafts());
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
  request: ReviewTarget,
  summary: string | undefined,
): void {
  session.heldValues.valueOf(DRAFTS, () => new HostedDrafts()).write(draftKey(request), summary);
}

class HostedDrafts {
  public readonly words = new Map<string, string>();
  readonly #changes = new Emitter<void>("hosted review drafts");
  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);

  public write(key: string, next: string | undefined): void {
    if (next === undefined) this.words.delete(key);
    else this.words.set(key, next);
    this.#changes.emit();
  }
}
