import { useSyncExternalStore } from "react";
import type { ReviewNote, ReviewNoteId, ReviewNoteSet } from "@ai-sidekicks/contracts/review-note";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { REVIEW_NOTE_STREAM } from "#shared/daemon/streams.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { useSharedFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { latestFrames } from "#renderer/services/daemon/latest-frame.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** The composer's count and Review's cards always refer to the same held set. */
export interface HeldReviewNotes {
  readonly notes: readonly ReviewNote[];
  readonly pendingReviews: ReviewNoteSet["pendingReviews"];
  readonly failed: boolean;
  readonly ready: boolean;
  readonly retry: (() => void) | undefined;
  /** Edits outlive a virtual row and never increase the daemon's held count. */
  readonly edits: ReadonlyMap<ReviewNoteId, NoteEdit>;
  readonly edit: (note: ReviewNote, body: string | undefined) => void;
  readonly finishEdit: (edit: NoteEdit) => void;
}

/** Hold one subscription until both the pane and the composer have closed. */
export function useReviewNotes(
  session: SessionStore | undefined,
  bridge: PlatformBridge | undefined,
): HeldReviewNotes {
  const id = session && heldIdAsWireId<SessionId>(session.sessionId);
  const { frame, failure, retry } = useSharedFrame(bridge, notes, id);
  const owner = session?.heldValues.valueOf(EDITS, () => {
    const edits = new NoteEdits();
    temporaryInput(session.heldValues).edits.push(edits.hasChanges);
    return edits;
  });
  const edits = useSyncExternalStore(owner?.subscribe ?? idle, owner?.snapshot ?? empty);
  return {
    notes: frame?.notes ?? NO_NOTES,
    pendingReviews: frame?.pendingReviews ?? [],
    failed: !!failure,
    ready: !!frame && !failure,
    retry,
    edits,
    edit: owner?.edit ?? (() => undefined),
    finishEdit: owner?.finish ?? (() => undefined),
  };
}

interface NoteEdit {
  readonly original: ReviewNote;
  readonly body: string;
}

const notes = latestFrames(REVIEW_NOTE_STREAM, (sessionId: SessionId) => ({ sessionId }));
const EDITS = new HeldValueKey<NoteEdits>();
const NO_NOTES: readonly ReviewNote[] = [];
const EMPTY: ReadonlyMap<ReviewNoteId, NoteEdit> = new Map();

function empty(): ReadonlyMap<ReviewNoteId, NoteEdit> {
  return EMPTY;
}

function idle(): () => void {
  return () => undefined;
}

/** Local edits stay with the session even after the last reader has left. */
class NoteEdits {
  readonly #changes = new Emitter<void>("held review note edits");
  #edits = EMPTY;

  public readonly snapshot = (): ReadonlyMap<ReviewNoteId, NoteEdit> => this.#edits;
  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);

  public readonly hasChanges = (): boolean => {
    for (const edit of this.#edits.values()) {
      if (edit.body !== edit.original.body) return true;
    }
    return false;
  };

  public readonly edit = (note: ReviewNote, body: string | undefined): void => {
    const edits = new Map(this.#edits);
    if (body === undefined) edits.delete(note.noteId);
    else edits.set(note.noteId, { original: note, body });
    this.#edits = edits;
    this.#changes.emit();
  };

  public readonly finish = (edit: NoteEdit): void => {
    if (this.#edits.get(edit.original.noteId) === edit) this.edit(edit.original, undefined);
  };
}
