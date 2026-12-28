// Asking the composer for the caret from a view that is not the composer. It carries a request,
// not a `ref`: the input element's lifetime belongs to the composer, and a stale handle would call
// `focus()` on a detached node. An ask with no composer mounted is dropped, with no queue or
// resend, so a late mount never pulls focus from what the person moved on to. It is an event, not
// a store, so nothing re-renders on an ask.

import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";

/** Typing targets the session and window of the original keydown. Explicit focus has no key. */
export interface ComposerFocusRequest {
  readonly sessionId: string;
  readonly event: KeyboardEvent;
}

const composerFocusRequests = new Emitter<ComposerFocusRequest | undefined>(
  "composer focus request",
);

/** Ask whichever composer is mounted to take the caret; nobody answers when none is mounted. */
export function requestComposerFocus(typing?: ComposerFocusRequest): void {
  composerFocusRequests.emit(typing);
}

/** The mounted command target decides whether its line may take the caret. */
export function subscribeToComposerFocus(
  takeFocus: (typing?: ComposerFocusRequest) => void,
): Unsubscribe {
  return composerFocusRequests.subscribe(takeFocus);
}
