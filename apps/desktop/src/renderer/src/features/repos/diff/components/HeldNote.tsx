import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { reviewNoteVersion } from "#renderer/services/daemon/session/review-note.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import { noteLocation, type ReviewSession } from "../review.js";

/** A held note belongs to the session. Only posted threads take replies. */
export function HeldNote({
  review,
  note,
  jump,
  removed = false,
}: {
  readonly review: ReviewSession;
  readonly note: ReviewNote;
  readonly jump?: (note: ReviewNote) => void;
  readonly removed?: boolean;
}): React.JSX.Element {
  const { bridge, sessionId, held, canEdit } = review;
  const { noteId } = note;
  const edit = held.edits.get(noteId);
  const { pending, reading, run, clear } = useReviewAct(bridge, noteId);
  // Keep the local words available to copy if a new reading arrives mid-edit.
  const changed =
    removed ||
    (edit !== undefined &&
      (edit.original.body !== note.body || edit.original.updatedAt !== note.updatedAt));
  return (
    <div className="meridian-review__card">
      {jump && !note.stranded ? (
        <button type="button" className="meridian-clickable-word" onClick={() => jump(note)}>
          {noteLocation(note)}
        </button>
      ) : (
        noteLocation(note)
      )}
      {note.stranded && " · stranded"}
      <code className="meridian-review__quote">{note.quote}</code>
      {edit === undefined ? (
        <div className="meridian-review__words">{note.body}</div>
      ) : (
        <textarea
          className="meridian-form__input"
          value={edit.body}
          readOnly={!canEdit}
          aria-label="Edit note"
          onChange={(event) => held.edit(edit.original, event.currentTarget.value)}
          disabled={pending}
        />
      )}
      <div className="meridian-review__line">
        {canEdit && edit !== undefined && !removed && (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending || changed || !edit.body.trim()}
            onClick={() =>
              run(async () => {
                const reply = await callDaemon(bridge, "session.reviewNote.update", {
                  sessionId,
                  original: reviewNoteVersion(edit.original),
                  body: edit.body,
                });
                if (reply.status === "served") held.finishEdit(edit);
                return reply;
              })
            }
          >
            Save
          </button>
        )}
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending || (!canEdit && !edit)}
          onClick={() => {
            clear();
            held.edit(note, edit === undefined ? note.body : undefined);
          }}
        >
          {edit === undefined ? "Edit" : "Cancel"}
        </button>
        {canEdit && !removed && (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending || changed}
            onClick={() =>
              run(async () => {
                const reply = await callDaemon(bridge, "session.reviewNote.delete", {
                  sessionId,
                  notes: [reviewNoteVersion(edit?.original ?? note)],
                });
                if (
                  edit &&
                  reply.status === "served" &&
                  reply.value.removedNoteIds.includes(noteId)
                ) {
                  held.finishEdit(edit);
                }
                return reply;
              })
            }
          >
            Delete
          </button>
        )}
      </div>
      {changed && !pending ? (
        <InlineRefusal
          code="review-note-changed"
          detail={
            removed
              ? "This note was removed. Copy your edit before cancelling."
              : "This note changed. Copy your edit, then cancel to see the latest version."
          }
        />
      ) : reading.status === "refused" ? (
        <InlineRefusal
          code="review-note-failed"
          detail={refusedActWords("change review note", reading.refusal)}
          attempt={reading.refusal}
        />
      ) : null}
    </div>
  );
}
