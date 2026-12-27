// Words coming back to the draft: a send that failed, a message the transcript hands back, and a
// waiting message put into the draft to edit and then sent or left; a child's steer the service
// refused comes back to its steer box the same way. Words handed back go ahead of anything typed
// since, so nothing the person typed is lost.

import type { DraftStore } from "#renderer/store/drafts.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Puts `words` back into the draft under `draftKey`, ahead of anything typed there since. */
export function returnWordsToDraft(draftStore: DraftStore, draftKey: string, words: string): void {
  draftStore.write(draftKey, wordsAheadOf(words, draftStore.read(draftKey)?.text ?? ""), {
    start: 0,
    end: 0,
  });
}

/** `words` handed back ahead of `typedSince`, on a line of their own when anything was typed. */
export function wordsAheadOf(words: string, typedSince: string): string {
  return words.length === 0
    ? typedSince
    : typedSince.length === 0
      ? words
      : `${words}\n${typedSince}`;
}

/** Escape leaves a waiting edit, but a changed historical message requires explicit discard. */
export function leaveMessageEdit(sessionStore: SessionStore): boolean {
  const edit = sessionStore.composerRequests.editSnapshot();
  if (edit === undefined) {
    return false;
  }
  if (edit.resend !== undefined && (edit.discardRequested === true || edit.hasChanges())) {
    sessionStore.composerRequests.publishEdit({ ...edit, discardRequested: true });
    return true;
  }
  sessionStore.composerRequests.publishEdit(undefined, true);
  return true;
}
