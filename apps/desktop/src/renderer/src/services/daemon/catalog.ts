import type { AGENT_DEFINITION_STREAM, SKILL_LIST_STREAM } from "#shared/daemon/streams.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import type { DaemonReply } from "./reply.js";

/** Open before reading so an edit cannot land in a gap. A streamed list supersedes any pending read. */
export function followCatalog<List>(
  bridge: PlatformBridge,
  stream: typeof AGENT_DEFINITION_STREAM | typeof SKILL_LIST_STREAM,
  read: (signal: AbortSignal) => Promise<DaemonReply<List>>,
  deliver: (list: List) => void,
  lost: (refusal: Refusal, retryStanding: RetryStanding) => void,
): () => void {
  const clock = new RealClock();
  const retries = new ReadRetries(clock);
  const listRetries = new ReadRetries(clock);
  let pending: AbortController | undefined;
  let refused = false;
  function refresh(): void {
    listRetries.cancel();
    pending?.abort();
    const request = new AbortController();
    pending = request;
    void read(request.signal).then((reply) => {
      if (request.signal.aborted) return;
      pending = undefined;
      if (reply.status === "served") {
        listRetries.noteRead();
        deliver(reply.value);
      } else lost(reply.refusal, listRetries.noteFailed(refresh));
    });
  }
  const release = openReopeningSubscription({
    signal: bridge.transportReconnect,
    subject: stream,
    clock,
    retries,
    firstOpenFailure: "refuseAndRetry",
    open: (send, end) => bridge.daemon.subscribe(stream, {}, send, end),
    onFrame: (payload) => {
      listRetries.noteRead();
      pending?.abort();
      pending = undefined;
      deliver(payload as List);
    },
    onReopened: refresh,
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        refused = true;
        pending?.abort();
        listRetries.cancel();
        lost(refusal, retries.standing!);
      }
    },
  });
  if (!refused) refresh();
  return () => {
    pending?.abort();
    listRetries.cancel();
    release();
  };
}
