import { useState } from "react";
import { AttachmentChip } from "#renderer/components/AttachmentChip/AttachmentChip.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { HeldReviewNotes } from "#renderer/services/daemon/session/hooks/useReviewNotes.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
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
  const [discard, setDiscard] = useState<HeldReviewNotes["notes"]>();
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal | string>();
  const scope = useReadScope(sessionStore, sessionId);
  const name = held.notes.length === 1 ? "1 note" : `${formatCount(held.notes.length)} notes`;

  async function open(): Promise<void> {
    if (pending) return;
    setPending(true);
    setFailure(undefined);
    const owner = scope.openRound();
    await frameStore.paneOpenRequests.readFileOpen(sessionId, owner.signal, async (signal) => {
      const reply = await readSessionWorkspace(bridge, sessionId, { signal });
      if (signal.aborted) return;
      if (reply.status === "refused") return setFailure(reply.refusal);
      if (!reply.value) return setFailure("Couldn't open review · Working folder gone");
      sessionStore.composerRequests.review("notes");
      frameStore.paneOpenRequests.request({
        sessionId,
        address: { kind: "diff", entity: reply.value },
      });
    });
    setPending(false);
  }

  async function remove(): Promise<void> {
    if (discard !== held.notes || discard[0] === undefined || pending) return;
    setPending(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "session.reviewNote.delete", {
      sessionId,
      noteIds: [discard[0].noteId, ...discard.slice(1).map((note) => note.noteId)],
    });
    setPending(false);
    if (reply.status === "refused") setFailure(reply.refusal);
    else setDiscard(undefined);
  }

  return (
    <>
      {held.failed && (
        <>
          Couldn't load notes <TryAgainButton onPress={held.retry} />
        </>
      )}
      {held.notes.length > 0 &&
        (discard === held.notes ? (
          <>
            Discard {name}?{" "}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={pending}
              onClick={() => setDiscard(undefined)}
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
            remove={() => setDiscard(held.notes)}
          />
        ))}
      {typeof failure === "string" ? failure : failure && <InlineRefusal {...failure} />}
    </>
  );
}
