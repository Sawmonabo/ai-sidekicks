import { useLayoutEffect, useRef, useState } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { useLineNotes } from "../hooks/useLineNotes.js";
import type { DiffFile, ReviewLine } from "../model.js";
import type { DiffLine } from "../line.js";
import { threadLine, type ReviewAnnotations } from "../review.js";
import { HeldNote } from "./HeldNote.js";
import { ReviewThreadCard } from "./ReviewThreadCard.js";

/** Match both sides of a split row to one annotation area below its right half. */
export function LineNotes({
  review,
  file,
  line,
  paired,
  split,
  editor,
  onDraftVisible,
}: {
  readonly review: ReviewAnnotations;
  readonly file: DiffFile;
  readonly line: DiffLine;
  readonly paired: DiffLine | undefined;
  readonly split: boolean;
  readonly editor: ReturnType<typeof useLineNotes>;
  readonly onDraftVisible?: ((visible: boolean) => void) | undefined;
}): React.JSX.Element {
  const { draft, act } = editor;
  const [standing] = useState(act.reading);
  const { hosted, target } = review;
  const head = paired ?? line;
  const number = head.headLineNumber ?? line.baseLineNumber;
  const added = head.headLineNumber !== undefined;
  function matches(anchor: ReviewLine | undefined): boolean {
    return (
      anchor?.path === file.path &&
      anchor.line === (anchor.side === "added" ? head.headLineNumber : line.baseLineNumber)
    );
  }
  const editing =
    !editor.detached && !editor.verifying && !editor.failed && draft && matches(draft)
      ? draft
      : undefined;
  const editingId = editing?.noteId;
  const input = useRef<HTMLTextAreaElement>(null);
  const starting = useRef<typeof editingId>(undefined);
  useLayoutEffect(() => {
    // Only the row whose gutter was pressed may take focus. Remounted drafts keep
    // their text without taking focus back from the file header or the scroller.
    if (editingId && starting.current === editingId) {
      starting.current = undefined;
      input.current?.focus();
    }
    if (!editingId || !onDraftVisible) return;
    onDraftVisible(true);
    return () => onDraftVisible(false);
  }, [editingId, onDraftVisible]);
  const notes = review.notes.filter((note) => !note.stranded && matches(note));
  const threads = hosted?.request.threads.filter((thread) => matches(threadLine(thread)));
  const canAdd = (!split || added) && editor.canAdd(file) && number !== undefined;
  return (
    <>
      {canAdd && (
        <span role="cell" className="meridian-review__gutter">
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label={`Add note on ${file.path} line ${number}`}
            disabled={draft !== undefined}
            onClick={() => {
              starting.current = editor.begin(file, {
                path: file.path,
                line: number,
                side: added ? "added" : "removed",
              });
            }}
          >
            +
          </button>
        </span>
      )}
      {editing || notes.length > 0 || threads?.length ? (
        <div role="cell" className="meridian-review__annotations">
          {editing && (
            <form
              className="meridian-review__card"
              onSubmit={(event) => {
                event.preventDefault();
                editor.save();
              }}
            >
              <textarea
                aria-label="Review note"
                value={editing.body}
                readOnly={!review.session.canEdit}
                disabled={act.pending}
                className="meridian-form__input"
                ref={input}
                onChange={(event) => editor.write(event.currentTarget.value)}
              />
              <div className="meridian-review__line">
                <button
                  type="submit"
                  className="meridian-clickable-word"
                  disabled={!review.session.canEdit || act.pending || !editing.body.trim()}
                >
                  Add note
                </button>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  disabled={act.pending}
                  onClick={() => editor.write(undefined)}
                >
                  Cancel
                </button>
              </div>
              {act.reading.status === "refused" && (
                <InlineRefusal
                  code="review-note-failed"
                  detail={addFailure(act.reading.refusal)}
                  attempt={act.reading.refusal}
                  isStanding={standing === act.reading}
                />
              )}
            </form>
          )}
          {notes.map((note) => (
            <HeldNote key={note.noteId} review={review.session} note={note} />
          ))}
          {hosted &&
            threads?.map((thread) => (
              <ReviewThreadCard
                review={hosted}
                key={JSON.stringify([hosted.request.url, thread.threadId])}
                thread={thread}
                selected={target?.threadId === thread.threadId}
              />
            ))}
        </div>
      ) : null}
    </>
  );
}

function addFailure(refusal: ExtendedRefusal): string {
  switch (refusal.code) {
    case "review-note-changed":
      return refusal.detail;
    case "git.action.unavailable":
      return "Couldn't add review note · Reload the comparison";
    case "session.reviewNote.notFound":
      return "Couldn't add review note · Note removed · Copy before canceling";
    default:
      return refusedActWords("add review note", refusal);
  }
}
