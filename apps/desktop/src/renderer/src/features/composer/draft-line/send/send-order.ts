// The order messages leave in: the order they were pressed. A message pressed while an earlier one
// is still on its way, waiting for its file's copy or for the service's answer, waits behind it, so
// the service queues them as they were pressed; one that failed lets the next go. Held with the
// session's store, one for the session's composer and one for each child's steer box, so a box
// mounted again keeps the order of the sends already on their way.

import type { AgentQueueItemCreateRequest } from "@ai-sidekicks/contracts/run/queue";
import { HeldValueKey } from "#renderer/store/session/held-values.js";

/** One box's sends, each let out once the one pressed before it has settled. */
export class SendOrder {
  #last: Promise<unknown> = Promise.resolve();
  #unanswered: AgentQueueItemCreateRequest | undefined;

  /** An unchanged retry asks the service for the same item, even after a lost answer. */
  public retryOf(request: AgentQueueItemCreateRequest): AgentQueueItemCreateRequest {
    const held = this.#unanswered;
    if (held === undefined || requestIdentity(held) !== requestIdentity(request)) {
      return request;
    }
    this.#unanswered = undefined;
    return held;
  }

  /** Keep the precise request while its words and files go back into the box. */
  public keepUnanswered(request: AgentQueueItemCreateRequest): void {
    this.#unanswered = request;
  }

  /** Runs `send` once every send queued before it has settled, answering what it answers. */
  public async after<TValue>(send: () => Promise<TValue>): Promise<TValue> {
    const run = this.#last.then(send, send);
    this.#last = run;
    return await run;
  }
}

/** The key one session's send order is held under in its store. */
export const SEND_ORDER: HeldValueKey<SendOrder> = new HeldValueKey<SendOrder>();

function requestIdentity(request: AgentQueueItemCreateRequest): string {
  const { clientIdempotencyKey: _key, ...sent } = request;
  return JSON.stringify(sent, Object.keys(sent).sort().concat(["name", "folderPath"]));
}
