import { useState } from "react";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import { noteLocation, type ReviewSession } from "../review.js";

/** A held note belongs to the session. Only posted threads take replies. */
export function HeldNote({
  review,
  note,
  jump,
}: {
  readonly review: ReviewSession;
  readonly note: ReviewNote;
  readonly jump?: (note: ReviewNote) => void;
}): React.JSX.Element {
  const { bridge, sessionId } = review;
  const { noteId } = note;
  const [edit, setEdit] = useState<string>();
  const { pending, reading, run, clear } = useReviewAct(bridge, noteId);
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
          value={edit}
          aria-label="Edit note"
          onChange={(event) => setEdit(event.currentTarget.value)}
          disabled={pending}
        />
      )}
      <div className="meridian-review__line">
        {edit !== undefined && (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending || !edit.trim()}
            onClick={() =>
              run(
                () =>
                  callDaemon(bridge, "session.reviewNote.update", {
                    sessionId,
                    noteId,
                    body: edit,
                  }),
                () => setEdit(undefined),
              )
            }
          >
            Save
          </button>
        )}
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending}
          onClick={() => {
            clear();
            setEdit(edit === undefined ? note.body : undefined);
          }}
        >
          {edit === undefined ? "Edit" : "Cancel"}
        </button>
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending}
          onClick={() =>
            run(() =>
              callDaemon(bridge, "session.reviewNote.delete", {
                sessionId,
                noteIds: [noteId],
              }),
            )
          }
        >
          Delete
        </button>
      </div>
      {reading.status === "refused" && <InlineRefusal {...reading.refusal} />}
    </div>
  );
}
