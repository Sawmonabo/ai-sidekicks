import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { useLineNotes } from "../hooks/useLineNotes.js";
import type { ReviewLine } from "../review.js";

/** A draft outside the visible rows stays available to copy or discard, even after a failed read. */
export function ReviewDraft({
  editor,
  onReturn,
}: {
  readonly editor: ReturnType<typeof useLineNotes>;
  readonly onReturn?: (draft: ReviewLine) => void;
}): React.JSX.Element | null {
  const { draft } = editor;
  if (!draft) return null;
  return (
    <div className="meridian-review__card">
      {onReturn &&
        (editor.failed ? (
          <InlineRefusal {...editor.failed.refusal} onTryAgain={editor.failed.retry} />
        ) : editor.verifying ? (
          <AnnouncedLine element="span" politeness="polite" words="Checking the draft location…" />
        ) : editor.detached ? (
          <AnnouncedLine
            element="span"
            politeness="polite"
            words="This draft belongs to another comparison"
          />
        ) : (
          <button type="button" className="meridian-clickable-word" onClick={() => onReturn(draft)}>
            Return to draft
          </button>
        ))}
      <textarea
        readOnly
        className="meridian-form__input"
        aria-label={`Note on ${draft.path} line ${draft.line}`}
        value={draft.body}
      />
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={editor.act.pending}
        onClick={() => editor.write(undefined)}
      >
        Discard draft
      </button>
    </div>
  );
}
