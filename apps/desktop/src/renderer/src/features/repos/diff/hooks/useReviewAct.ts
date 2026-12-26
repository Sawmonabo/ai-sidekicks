import { useCallback, useMemo, useSyncExternalStore } from "react";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import { unwrapDaemonReply, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { ActController } from "../../acts/controller.js";
import { useActController } from "../../acts/hooks/useActController.js";
import type { ActSettlementReading } from "../../acts/reading.js";

/** One pending write per control, with a refusal that leaves the draft editable. */
export function useReviewAct(subject: object, key: string): ReviewAct {
  const { controller, reading } = useActController(
    subject,
    key,
    () => new ActController<Completed>({ label: "review" }),
  );
  return useReviewAction(controller, reading);
}

interface NotesTransfer {
  readonly controller: ActController<Completed>;
  placed: readonly ReviewNote[] | undefined;
}

const NOTES_TRANSFER = new HeldValueKey<NotesTransfer>();

/** Placement and deletion are one act even if the pane closes and reopens between them. */
export function useNotesTransfer(session: SessionStore): {
  readonly placed: readonly ReviewNote[] | undefined;
  readonly setPlaced: (placed: readonly ReviewNote[] | undefined) => void;
  readonly action: ReviewAct;
} {
  const transfer = session.heldValues.valueOf(NOTES_TRANSFER, () => ({
    controller: new ActController<Completed>({ label: "transfer review notes" }),
    placed: undefined,
  }));
  const action = useHeldReviewAction(transfer.controller);
  return {
    action,
    placed: transfer.placed,
    setPlaced: (placed) => {
      transfer.placed = placed;
    },
  };
}

/** A session-owned act can finish while the view that sent it is closed. */
export function useHeldReviewAction(controller: ActController<Completed>): ReviewAct {
  const subscribe = useCallback((notify: () => void) => controller.subscribe(notify), [controller]);
  const reading = useSyncExternalStore(subscribe, () => controller.snapshot);
  return useReviewAction(controller, reading);
}

function useReviewAction(
  controller: ActController<Completed>,
  reading: ActSettlementReading<Completed>,
): ReviewAct {
  return useMemo<ReviewAct>(
    () => ({
      reading,
      pending: reading.status === "sending",
      clear: () => controller.clearAct(),
      run: (send, done) => {
        void controller.act(
          async () => unwrapDaemonReply(await send()),
          (value) => {
            if (!controller.isDisposed) done?.(value);
            return { status: "done" };
          },
        );
      },
    }),
    [controller, reading],
  );
}

type Completed = { readonly status: "done" };

interface ReviewAct {
  readonly reading: ActSettlementReading<Completed>;
  readonly pending: boolean;
  readonly clear: () => void;
  readonly run: <T>(send: () => Promise<DaemonReply<T>>, done?: (value: T) => void) => void;
}
