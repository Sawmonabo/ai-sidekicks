// A window's one handle on the worker that aligns long replaced line pairs, so a minified line's
// comparison never holds the window's own thread. The worker starts with the first pair asked of
// it and ends as soon as no pair is pending, so a window with no long pair in flight runs none.

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { type IntralineSegmentPair } from "../word-alignment.js";
import type { AlignmentReply, AlignmentRequest } from "./script.js";
import AlignmentWorkerScript from "./script.js?worker";

/**
 * The alignment worker of one window, shared by every diff the window draws. Not terminal: a pair
 * asked after the worker ended, failed or was terminated starts a new one.
 */
export class AlignmentWorker {
  readonly #pendingById = new Map<number, PendingAlignment>();
  #worker: Worker | undefined;
  #posted: number | undefined;
  #nextRequestId = 0;

  /**
   * Align one pair on the worker. Rejects when the worker fails, which is recorded in the window's
   * diagnostics once per failure. Aborting `signal` drops the pair, and the promise never settles.
   */
  public align(
    previousText: string,
    nextText: string,
    signal: AbortSignal,
  ): Promise<IntralineSegmentPair> {
    const requestId = this.#nextRequestId;
    this.#nextRequestId += 1;
    return new Promise((resolve, reject) => {
      if (signal.aborted) return;
      const onAbort = (): void => {
        this.#settle(requestId);
      };
      signal.addEventListener("abort", onAbort, { once: true });
      this.#pendingById.set(requestId, {
        request: { requestId, previousText, nextText },
        resolve,
        reject,
        detach: () => {
          signal.removeEventListener("abort", onAbort);
        },
      });
      this.#postNext();
    });
  }

  /** End the worker now, as its window closes. A pair still on it never settles. */
  public terminate(): void {
    for (const pending of this.#pendingById.values()) {
      pending.detach();
    }
    this.#pendingById.clear();
    this.#end();
  }

  // Keep queued work here where a row leaving the viewport can still remove it. At most
  // the one comparison already running can outlive a row while other rows need the worker.
  #postNext(): void {
    while (this.#posted === undefined) {
      const next = this.#pendingById.values().next();
      if (next.done) return;
      const { request } = next.value;
      this.#posted = request.requestId;
      try {
        this.#started().postMessage(request);
      } catch (cause) {
        // A rejected dispatch belongs to this pair. Keep the other readers' requests.
        this.#posted = undefined;
        const pending = this.#settle(request.requestId);
        const error = new Error("could not start the intraline alignment", { cause });
        pending?.reject(error);
        recordWorkerFailure(error);
      }
    }
  }

  #started(): Worker {
    if (this.#worker !== undefined) {
      return this.#worker;
    }
    const worker = new AlignmentWorkerScript();
    this.#worker = worker;
    worker.addEventListener("message", (event: MessageEvent<AlignmentReply>) => {
      if (this.#worker !== worker || event.data.requestId !== this.#posted) return;
      this.#posted = undefined;
      this.#settle(event.data.requestId)?.resolve(event.data.pair);
      this.#postNext();
    });
    // A worker that cannot load or throws fails every alignment it holds; none is dropped.
    worker.addEventListener("error", (event: ErrorEvent) => {
      if (this.#worker !== worker) return;
      this.#failAll(new Error(`the intraline alignment worker failed: ${event.message}`));
    });
    worker.addEventListener("messageerror", () => {
      if (this.#worker !== worker) return;
      this.#failAll(new Error("the intraline alignment worker sent a reply that did not arrive"));
    });
    return worker;
  }

  /** Take one pair off the worker, ending the worker when it was the last. */
  #settle(requestId: number): PendingAlignment | undefined {
    const pending = this.#pendingById.get(requestId);
    pending?.detach();
    this.#pendingById.delete(requestId);
    if (this.#pendingById.size === 0) {
      this.#end();
    }
    return pending;
  }

  #failAll(error: Error): void {
    const failed = [...this.#pendingById.values()];
    this.#pendingById.clear();
    this.#end();
    for (const pending of failed) {
      pending.detach();
      pending.reject(error);
    }
    recordWorkerFailure(error);
  }

  #end(): void {
    const worker = this.#worker;
    this.#worker = undefined;
    this.#posted = undefined;
    worker?.terminate();
  }
}

function recordWorkerFailure(error: Error): void {
  recordRejectedRequest("features/repos/diff/intraline", "alignment-worker-failed", error);
}

interface PendingAlignment {
  readonly request: AlignmentRequest;
  readonly resolve: (pair: IntralineSegmentPair) => void;
  readonly reject: (error: Error) => void;
  /** Stop listening for the pair's abort. */
  readonly detach: () => void;
}
