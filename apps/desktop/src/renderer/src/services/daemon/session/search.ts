import { CONNECTION_UNAVAILABLE_CODE } from "@ai-sidekicks/contracts/jsonrpc/message";
import { REQUEST_UNSENDABLE_CODE } from "#shared/daemon/forwarding.js";
import type { Clock } from "#renderer/lib/clock.js";
import { knownRefusalCause, refusalWords } from "#renderer/lib/code-words.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { settleUnlessAbandoned } from "#renderer/lib/reads/scope.js";
import { CALL_REJECTED_FALLBACK, type DaemonReply } from "../reply.js";

/** Give each search read one delayed retry for an unreachable service, including an explicit step. */
export async function readSearch<Value>(
  clock: Clock,
  signal: AbortSignal,
  read: () => Promise<DaemonReply<Value>>,
): Promise<DaemonReply<Value>> {
  let reply = await read();
  if (
    !signal.aborted &&
    reply.status === "refused" &&
    (reply.refusal.code === CONNECTION_UNAVAILABLE_CODE ||
      reply.refusal.code === CALL_REJECTED_FALLBACK.code)
  ) {
    const retries = new ReadRetries(clock);
    const waiting = new Promise<void>((resolve) => {
      retries.noteFailed(resolve);
    });
    await settleUnlessAbandoned(waiting, signal);
    retries.cancel();
    if (!signal.aborted) reply = await read();
  }
  if (reply.status === "served") return reply;

  const { code, reason } = reply.refusal;
  const detail = `Search failed · ${searchFailureCause(code, reason)}`;
  return { status: "refused", refusal: { ...reply.refusal, detail } };
}

function searchFailureCause(code: string, reason: string | undefined): string {
  switch (code) {
    case REQUEST_UNSENDABLE_CODE:
      return "Request could not be sent";
    case "reply-unreadable":
      return "Results could not be read";
    case "session.search.cursorUnresolvable":
      return "Results changed";
    case CALL_REJECTED_FALLBACK.code:
      return "Background service unavailable";
    default:
      return knownRefusalCause(code, reason) ?? refusalWords(code, reason) ?? "Request refused";
  }
}
