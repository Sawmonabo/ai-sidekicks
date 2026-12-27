// What the steer box says when the service refuses a steer outright: the steer never reached the
// child's queue, so it reads as a failed send does, `Send failed · <cause>` in the composer's words.

import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { answerLost, CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import { DAEMON_REFUSAL_ORIGIN, sendFailedLabel } from "../draft-line/send/refusals.js";

const STEER_REFUSAL_ORIGIN = "steer";

/**
 * The line a steer the service refused leaves under the box. Its code is the box's own, so the
 * line draws its words as written rather than the refusal code's words alone.
 */
export function steerSendFailedRefusal(rejection: unknown): {
  refusal: Refusal;
  unanswered: boolean;
} {
  const refusal = normalizeWireRejection(DAEMON_REFUSAL_ORIGIN, rejection, CALL_REJECTED_FALLBACK);
  return {
    refusal: refuse(STEER_REFUSAL_ORIGIN, "send-failed", sendFailedLabel(refusal)),
    unanswered: answerLost({ status: "refused", refusal }),
  };
}
