import { useMemo } from "react";
import { unwrapDaemonReply, type DaemonReply } from "#renderer/services/daemon/reply.js";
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
