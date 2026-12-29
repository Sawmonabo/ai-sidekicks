// A refused steer never reached the queue. A lost reply may still have a receipt.

import { connectionPreventedSend } from "#renderer/lib/code-words.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { answerLost, CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import { DAEMON_REFUSAL_ORIGIN, sendFailedLabel } from "../draft-line/send/refusals.js";

const STEER_REFUSAL_ORIGIN = "steer";

/** The request may already be queued. A retry must check its receipt before sending. */
export function unconfirmedSteer(previous?: Refusal): Refusal {
  // Keep the refusal a late confirmation can withdraw across a failed receipt lookup.
  if (previous?.code === "send-unconfirmed") return previous;
  return refuse(
    STEER_REFUSAL_ORIGIN,
    "send-unconfirmed",
    "Delivery unconfirmed · We’ll check before retrying",
  );
}

/**
 * The line a steer the service refused leaves under the box. Its code is the box's own, so the
 * line draws its words as written rather than the refusal code's words alone.
 */
export function steerSendFailedRefusal(rejection: unknown): {
  refusal: Refusal;
  unanswered: boolean;
} {
  const refusal = normalizeWireRejection(DAEMON_REFUSAL_ORIGIN, rejection, CALL_REJECTED_FALLBACK);
  const unanswered =
    answerLost({ status: "refused", refusal }) &&
    !connectionPreventedSend(refusal.code, refusal.reason);
  return {
    refusal: unanswered
      ? unconfirmedSteer()
      : refuse(STEER_REFUSAL_ORIGIN, "send-failed", sendFailedLabel(refusal)),
    unanswered,
  };
}
