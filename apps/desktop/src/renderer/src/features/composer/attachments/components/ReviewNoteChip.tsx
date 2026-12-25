import { useState } from "react";
import { AttachmentChip } from "#renderer/components/AttachmentChip/AttachmentChip.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { HeldReviewNotes } from "#renderer/services/daemon/session/hooks/useReviewNotes.js";
import { reviewNoteVersion } from "#renderer/services/daemon/session/review-note.js";
import { openReview } from "#renderer/services/daemon/session/open-changes.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

/** Discard only the notes that were visible when the confirmation opened. */
export function ReviewNoteChip({
  composer,
  held,
}: {
  readonly composer: ComposerProps;
  readonly held: HeldReviewNotes;
}): React.JSX.Element {
  const { sessionStore, frameStore, bridge } = composer;
  const sessionId = heldIdAsWireId<SessionId>(sessionStore.sessionId);
  const editing = held.edits.size > 0 ? "editing" : undefined;
  const { value: confirming, publish: confirm } = useSubjectScopedState(
    held.notes,
    editing,
    () => false,
  );
  const [pending, setPending] = useState(false);
  const { value: failure, publish: setFailure } = useSubjectScopedState<string | undefined>(
    sessionStore,
    editing,
    () => undefined,
  );
  const scope = useReadScope(sessionStore, sessionId);
  const name = held.notes.length === 1 ? "1 note" : `${formatCount(held.notes.length)} notes`;

  async function open(): Promise<void> {
    if (pending) return;
    setPending(true);
    setFailure(undefined);
    const owner = scope.openRound();
    const refusal = await openReview(bridge, sessionStore, frameStore, owner.signal, "notes");
    if (!owner.isCurrent) return;
    if (refusal) setFailure(refusedActWords("open Review", refusal));
    setPending(false);
  }

  async function remove(): Promise<void> {
    const [first, ...rest] = held.notes;
    if (!confirming || !first || pending || editing) return;
    setPending(true);
    const owner = scope.openRound();
    setFailure(undefined);
    const reply = await callDaemon(bridge, "session.reviewNote.delete", {
      sessionId,
      notes: [reviewNoteVersion(first), ...rest.map(reviewNoteVersion)],
    });
    if (!owner.isCurrent) return;
    setPending(false);
    if (reply.status === "refused") {
      setFailure(refusedActWords("discard notes", reply.refusal));
      return;
    }
    confirm(false);
    if (reply.value.removedNoteIds.length !== held.notes.length) {
      setFailure("Some notes changed or were already removed. New edits were kept.");
    }
  }

  return (
    <>
      {held.failed && (
        <InlineRefusal
          isQuiet
          code="review-notes-read"
          detail="Couldn't load notes"
          onTryAgain={held.retry}
        />
      )}
      {held.notes.length > 0 &&
        (confirming ? (
          <>
            Discard {name}?{" "}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={pending}
              onClick={() => confirm(false)}
            >
              Cancel
            </button>{" "}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={pending}
              onClick={() => void remove()}
            >
              Discard
            </button>
          </>
        ) : (
          <AttachmentChip
            review
            name={name}
            sizeBytes={undefined}
            open={() => void open()}
            remove={() => {
              if (pending) return;
              if (editing) {
                setFailure("Save or cancel your edits in Review before discarding notes.");
                return;
              }
              setFailure(undefined);
              confirm(true);
            }}
          />
        ))}
      {failure && <InlineRefusal code="review-notes-failed" detail={failure} />}
    </>
  );
}
