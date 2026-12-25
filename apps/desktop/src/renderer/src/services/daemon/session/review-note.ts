import type { ReviewNote, ReviewNoteVersion } from "@ai-sidekicks/contracts/review-note";

/** Carry the words the person saw through an asynchronous edit, discard or handoff. */
export function reviewNoteVersion({ noteId, body, updatedAt }: ReviewNote): ReviewNoteVersion {
  return { noteId, body, updatedAt };
}
