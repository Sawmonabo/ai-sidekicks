import type { DaemonCallOutcome } from "#shared/daemon/forwarding.js";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import { DaemonRefusal } from "../services/daemon/client/process.js";
import { pageSafeMessage } from "./page-safe-message.js";

/** Keep service refusals intact across IPC and keep OS paths out of page errors. */
export async function answerServiceCall(run: () => Promise<unknown>): Promise<DaemonCallOutcome> {
  try {
    return { outcome: "served", value: await run() };
  } catch (failure) {
    return failure instanceof DaemonRefusal
      ? { outcome: "refused", refusal: failure.refusal }
      : { outcome: "failed", message: pageSafeMessage(failure, NOT_ANSWERING_MESSAGE) };
  }
}
