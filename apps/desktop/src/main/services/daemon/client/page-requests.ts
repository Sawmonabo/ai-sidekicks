import type { DaemonRequestOutcome } from "@ai-sidekicks/client-sdk";
import { MAX_CALLS_IN_FLIGHT } from "@ai-sidekicks/contracts/jsonrpc/message";
import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import { MACHINE_EDITOR_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/machine/editor";
import { PREVIEW_PAGE_HOST_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/preview/page-host";
import type { ClientHelperDaemonClient } from "./addon.js";
import type { PageHostAnswer, PageHostAsk } from "./messages.js";

/** Forward page-host calls and the editor read over the helper's private parent port. A dropped link
 * settles every unanswered ask so nothing can answer a future connection's request. */
export class PageRequests {
  readonly #send: (request: PageHostAsk) => void;
  readonly #pending = new Map<number, (outcome: DaemonRequestOutcome) => void>();
  #next = 0;

  public constructor(send: (request: PageHostAsk) => void) {
    this.#send = send;
  }

  public register(client: ClientHelperDaemonClient, current: () => boolean): void {
    for (const { method } of [
      ...Object.values(PREVIEW_PAGE_HOST_METHOD_DESCRIPTORS),
      MACHINE_EDITOR_METHOD_DESCRIPTORS["machine.editor.list"],
    ]) {
      if (method === "preview.page.edit") continue;
      client.answerDaemonRequests(method, async (request) => {
        if (!current()) throw new Error("The page host link closed.");
        if (this.#pending.size >= MAX_CALLS_IN_FLIGHT) throw new Error("The page host is busy.");
        const askId = this.#next++;
        const pending = Promise.withResolvers<DaemonRequestOutcome>();
        this.#pending.set(askId, pending.resolve);
        try {
          this.#send({
            kind: "page.requested",
            askId,
            request: { method, params: JSON.parse(request.json) } as PageHostAsk["request"],
          });
          return await pending.promise;
        } finally {
          this.#pending.delete(askId);
        }
      });
    }
  }

  public settle(answer: PageHostAnswer): void {
    this.#pending.get(answer.askId)?.(
      "error" in answer
        ? { error: answer.error }
        : { reply: { json: answer.json, attachments: [] } },
    );
  }

  public close(): void {
    for (const settle of this.#pending.values())
      settle({
        error: { code: JsonRpcErrorCode.RequestCanceled, message: "The page host link closed." },
      });
    this.#pending.clear();
  }
}
