import { useSyncExternalStore } from "react";
import type { ReviewNote, ReviewNoteId, ReviewNoteSet } from "@ai-sidekicks/contracts/review-note";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { REVIEW_NOTE_STREAM } from "#shared/daemon/streams.js";
import type { Clock } from "#renderer/lib/clock.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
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
  const clock = useBridgeClock();
  const feed =
    session && bridge
      ? session.heldValues.valueOf(
          NOTES,
          () => new ReviewNotes(bridge, heldIdAsWireId<SessionId>(session.sessionId), clock),
        )
      : undefined;
  return useSyncExternalStore(feed?.subscribe ?? idle, feed?.snapshot ?? empty);
}

interface NoteEdit {
  readonly original: ReviewNote;
  readonly body: string;
}

const NOTES = new HeldValueKey<ReviewNotes>();
const EMPTY: HeldReviewNotes = {
  notes: [],
  pendingReviews: [],
  ready: false,
  failed: false,
  retry: undefined,
  edits: new Map(),
  edit: () => undefined,
  finishEdit: () => undefined,
};

function empty(): HeldReviewNotes {
  return EMPTY;
}

function idle(): () => void {
  return () => undefined;
}

class ReviewNotes {
  readonly #changes = new Emitter<void>("held review notes");
  readonly #bridge: PlatformBridge;
  readonly #sessionId: SessionId;
  readonly #clock: Clock;
  #release: (() => void) | undefined;
  #held: HeldReviewNotes = EMPTY;

  public readonly snapshot = (): HeldReviewNotes => this.#held;

  public readonly subscribe = (listener: () => void): (() => void) => {
    const unsubscribe = this.#changes.subscribe(listener);
    if (!this.#release) this.#open();
    return () => {
      unsubscribe();
      if (!this.#changes.hasSinks) {
        this.#release?.();
        this.#release = undefined;
        this.#held = { ...EMPTY, edits: this.#held.edits };
      }
    };
  };

  readonly #edit = (note: ReviewNote, body: string | undefined): void => {
    const edits = new Map(this.#held.edits);
    if (body === undefined) edits.delete(note.noteId);
    else edits.set(note.noteId, { original: note, body });
    this.#held = { ...this.#held, edits };
    this.#changes.emit();
  };

  readonly #finishEdit = (edit: NoteEdit): void => {
    if (this.#held.edits.get(edit.original.noteId) === edit) {
      this.#edit(edit.original, undefined);
    }
  };

  public constructor(bridge: PlatformBridge, sessionId: SessionId, clock: Clock) {
    this.#bridge = bridge;
    this.#sessionId = sessionId;
    this.#clock = clock;
  }

  #open(): void {
    this.#release?.();
    const retries = new ReadRetries(this.#clock);
    const retry = () => {
      if (this.#held.retry !== retry || !this.#changes.hasSinks) return;
      this.#held = { ...this.#held, retry: undefined };
      this.#changes.emit();
      this.#open();
    };
    this.#release = openReopeningSubscription<ReviewNoteSet>({
      signal: this.#bridge.transportReconnect,
      subject: REVIEW_NOTE_STREAM,
      firstOpenFailure: "refuseAndRetry",
      clock: this.#clock,
      retries,
      open: (deliver, ended) =>
        this.#bridge.daemon.subscribe(
          REVIEW_NOTE_STREAM,
          { sessionId: this.#sessionId },
          deliver,
          ended,
        ),
      onFrame: ({ notes, pendingReviews }) => {
        this.#held = {
          notes,
          pendingReviews,
          failed: false,
          ready: true,
          retry: undefined,
          edits: this.#held.edits,
          edit: this.#edit,
          finishEdit: this.#finishEdit,
        };
        this.#changes.emit();
      },
      onReopenRefusal: (refusal) => {
        if (refusal === undefined && !this.#held.failed) return;
        this.#held = {
          ...this.#held,
          failed: true,
          ready: false,
          retry: refusal && retries.standing === "spent" ? retry : undefined,
        };
        this.#changes.emit();
      },
    });
  }
}
