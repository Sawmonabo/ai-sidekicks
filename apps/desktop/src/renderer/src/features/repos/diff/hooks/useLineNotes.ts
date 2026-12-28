import { useMemo, useSyncExternalStore } from "react";
import type {
  ReviewNoteId,
  SessionReviewNoteAddRequest,
} from "@ai-sidekicks/contracts/review-note";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { ActController } from "../../acts/controller.js";
import type { DiffFile, DiffModel } from "../model.js";
import {
  matchesNoteAnchor,
  noteAnchor,
  type ReviewAnnotations,
  type ReviewLine,
} from "../review.js";
import { useCatalogPath } from "./useCatalogPath.js";
import { useHeldReviewAction } from "./useReviewAct.js";

const DRAFT = new HeldValueKey<LineDraft>();

/** Keep the draft accessible without a diff. Only the original comparison can save it. */
export function useLineNotes(
  diff: DiffModel | undefined,
  review: ReviewAnnotations | undefined,
): LineEditor {
  const session = review?.session.session;
  const owner = useMemo(
    () =>
      session?.heldValues.valueOf(DRAFT, () => {
        const line = new LineDraft();
        temporaryInput(session.heldValues).recovery.register(line.unsent, line.subscribe);
        return line;
      }) ?? new LineDraft(),
    [session],
  );
  const draft = useSyncExternalStore(owner.subscribe, owner.snapshot);
  const { file: draftFile, pending, failure, retry } = useCatalogPath(diff, draft?.path);
  const act = useHeldReviewAction(owner.controller);
  return useMemo<LineEditor>(() => {
    const checkout = diff?.checkout;
    const comparisonTag = diff?.comparisonTag;
    const detached =
      draft !== undefined &&
      (!diff ||
        !review ||
        !checkout ||
        !comparisonTag ||
        draft.sessionId !== review.session.sessionId ||
        draft.checkout.workspaceId !== checkout.workspaceId ||
        draft.checkout.version !== checkout.version ||
        (!pending && !failure && !matchesNoteAnchor(diff, review.comparison, draftFile, draft)));
    return {
      draft,
      detached,
      verifying: !detached && !!pending,
      failed:
        !detached && failure && review
          ? {
              refusal: failure,
              retry: diff?.catalog?.comparison.lost.aborted
                ? review.reload
                : (retry ?? review.reload),
            }
          : undefined,
      write: (body) => {
        if (draft) owner.edit(draft, body === undefined ? undefined : { ...draft, body });
      },
      act,
      canAdd: (file) =>
        !!(
          diff &&
          review?.session.canEdit &&
          checkout &&
          comparisonTag &&
          noteAnchor(diff, review.comparison, file)
        ),
      begin: (file, line) => {
        if (draft || !diff || !review?.session.canEdit || !checkout || !comparisonTag) return;
        const anchor = noteAnchor(diff, review.comparison, file);
        if (!anchor) return;
        return owner.edit(draft, {
          sessionId: review.session.sessionId,
          checkout,
          noteId: heldIdAsWireId<ReviewNoteId>(crypto.randomUUID()),
          comparison: anchor,
          path: file.path,
          line: line.line,
          side: line.side,
          body: "",
          ...(file.change.kind === "renamed" ? { oldPath: file.change.renamedFrom } : {}),
        });
      },
      save: () => {
        if (
          !review?.session.canEdit ||
          !comparisonTag ||
          detached ||
          pending ||
          failure ||
          !draft?.body.trim() ||
          owner.snapshot() !== draft
        )
          return;
        act.run<unknown>(
          async () => {
            const reply = await callDaemon(review.session.bridge, "session.reviewNote.add", {
              ...draft,
              comparisonTag,
            });
            // After a lost reply a retry can find the first Add already held under this id.
            if (reply.status === "served" && reply.value.note.body !== draft.body) {
              return {
                status: "refused",
                refusal: refuse(
                  "review",
                  "review-note-changed",
                  "Couldn't save edits · Note changed · Copy before canceling",
                ),
              } as const;
            }
            return reply;
          },
          () => {
            owner.replace(draft, undefined);
          },
        );
      },
    };
  }, [draft, owner, act, review, diff, draftFile, pending, failure, retry]);
}

type Draft = Omit<SessionReviewNoteAddRequest, "comparisonTag">;

/** The unsaved words and a pending Add belong to the session, even between pane visits. */
class LineDraft {
  public readonly controller = new ActController<{ readonly status: "done" }>({
    label: "add review note",
  });
  readonly #changes = new Emitter<void>("review note draft");
  #draft: Draft | undefined;

  public readonly snapshot = (): Draft | undefined => this.#draft;
  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);
  public readonly unsent = () => {
    const draft = this.#draft;
    if (!draft?.body) return [];
    return [
      {
        text: draft.body,
        label: `Note · ${draft.path}:${draft.line}`,
        ...(this.controller.snapshot.status !== "sending" && {
          discard: () => this.edit(draft, undefined),
        }),
      },
    ];
  };

  public constructor() {
    this.controller.subscribe(() => this.#changes.emit());
  }

  public edit(expected: Draft | undefined, next: Draft | undefined): ReviewNoteId | undefined {
    if (this.controller.snapshot.status === "sending" || this.#draft !== expected) return;
    this.controller.clearAct();
    return this.replace(expected, next);
  }

  public replace(expected: Draft | undefined, next: Draft | undefined): ReviewNoteId | undefined {
    if (this.#draft !== expected) return;
    this.#draft = next;
    this.#changes.emit();
    return next?.noteId;
  }
}

interface LineEditor {
  readonly detached: boolean;
  readonly verifying: boolean;
  readonly failed:
    | {
        readonly refusal: NonNullable<ReturnType<typeof useCatalogPath>["failure"]>;
        readonly retry: () => void;
      }
    | undefined;
  readonly draft: Draft | undefined;
  readonly write: (body: string | undefined) => void;
  readonly act: ReturnType<typeof useHeldReviewAction>;
  readonly canAdd: (file: DiffFile) => boolean;
  readonly begin: (file: DiffFile, line: ReviewLine) => ReviewNoteId | undefined;
  readonly save: () => void;
}
