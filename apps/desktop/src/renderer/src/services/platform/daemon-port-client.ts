// The page's daemon wire over its port to the client helper. A call or a stream waits while no port
// is held, and the first one asks the preload for a port. When the port closes, as it does when the
// helper exits, every call still waiting fails once and every open stream ends as failed, and a new
// port is asked for at once: main hands it to the helper it starts again. The stream owners reopen
// what they held from the cursors they kept; only main's `daemon.status` topic, which rides IPC,
// says whether the service can be reached. Bytes cross beside the JSON: each `Uint8Array` in the
// params is sent as a `{"$bytes": n}` member and its bytes, and a reply's or a value's bytes come
// back beside it. A request the helper did not send, one that broke its method's contract or
// carried a file token main would not swap, fails with the app's own `request-unsendable` error.
// A pane's typing into a shell rides the same port, and what it is told of its writes, the input
// handed back unsent among them, comes back by its output subscription until its input is told
// `closed`; a port that closes tells each input still open `closed`, newest first, before the
// streams end, since nothing more comes from that helper.

import type {
  SubscribeAcknowledgmentResponse,
  SubscriptionId,
} from "@ai-sidekicks/contracts/jsonrpc/streaming";

import { DAEMON_PORT_MESSAGE } from "#shared/bridge-channels.js";
import { requestUnsendable, type DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import type {
  ClientHelperWindowAnswer,
  ClientHelperWindowRequest,
} from "#shared/daemon/port-message.js";
import { DAEMON_STATUS_TOPIC, NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import type {
  DaemonPreload,
  DaemonWire,
  FilePathRef,
  ServedDaemonCall,
  ShellInput,
  ShellWriteAnswer,
  Unsubscribe,
} from "#shared/preload-api.js";
import { withBytesTaken } from "../daemon/wire/attachments.js";

/** The page's end of a channel to the client helper: a DOM `MessagePort`, with Electron's close. */
export interface DaemonPort {
  onmessage: ((event: { readonly data: unknown }) => void) | null;
  onclose: (() => void) | null;
  postMessage(message: ClientHelperWindowRequest): void;
  start(): void;
}

/** The window the preload posts each new port to. */
export interface DaemonPortWindow {
  addEventListener(
    type: "message",
    listener: (event: {
      readonly source: unknown;
      readonly data: unknown;
      readonly ports: readonly DaemonPort[];
    }) => void,
  ): void;
}

/** The calls and streams one window holds over its port to the client helper. */
export class DaemonPortClient {
  readonly #preload: Pick<DaemonPreload, "openPort">;
  #port: DaemonPort | undefined;
  #isPortAsked = false;
  /** Requests made while no port was held, sent in order once one arrives. */
  readonly #waiting: ClientHelperWindowRequest[] = [];
  readonly #calls = new Map<number, PendingCall>();
  readonly #streams = new Map<number, OpenStream>();
  /** Each open shell input's listener, by the output subscription it is bound to. */
  readonly #shellAnswers = new Map<SubscriptionId, (answer: ShellWriteAnswer) => void>();
  #nextId = 0;

  public constructor(preload: Pick<DaemonPreload, "openPort">, page: DaemonPortWindow) {
    this.#preload = preload;
    page.addEventListener("message", (event) => {
      const port = event.ports[0];
      if (event.source === page && event.data === DAEMON_PORT_MESSAGE && port !== undefined) {
        this.#adopt(port);
      }
    });
  }

  /**
   * Call `method`. Resolves with the reply, its bytes and the tokens main minted for its paths;
   * rejects with the refusal in the wire's shape, the app's `request-unsendable` error when the
   * helper did not send it, or an `Error` when the helper failed it or the port closed first.
   */
  public call(method: string, params: unknown): Promise<ServedDaemonCall<unknown>> {
    const callId = this.#nextId++;
    const answered = new Promise<ServedDaemonCall<unknown>>((resolve, reject) => {
      this.#calls.set(callId, { resolve, reject });
    });
    const attachments: Uint8Array[] = [];
    this.#send({
      kind: "call",
      callId,
      method,
      params: withBytesTaken(params, attachments),
      attachments,
    });
    return answered;
  }

  /**
   * Open a stream of `event`, delivering each value, its bytes and the tokens main minted for the
   * paths it offers until it is closed or ends; its end is told once, unless the page closed it
   * first. `onOpened` is told the subscription's id when the acknowledgment is the id alone.
   */
  public subscribe(
    event: string,
    params: unknown,
    deliver: StreamDelivery,
    onEnded: ((end: DaemonSubscriptionEnd) => void) | undefined,
    onOpened?: ((subscriptionId: SubscriptionId) => void) | undefined,
  ): Unsubscribe {
    const streamId = this.#nextId++;
    this.#streams.set(streamId, { deliver, onEnded, onOpened });
    const attachments: Uint8Array[] = [];
    this.#send({
      kind: "stream.open",
      streamId,
      method: event,
      params: withBytesTaken(params, attachments),
      attachments,
    });
    return () => {
      if (this.#streams.delete(streamId)) {
        this.#send({ kind: "stream.close", streamId });
      }
    };
  }

  /**
   * Type into the shell `outputSubscriptionId` follows, telling `onAnswer` what the helper says of
   * the input's writes and the input it hands back unsent, until it tells `closed`: after the
   * input's close, once the helper has handed back all it held.
   */
  public openShellInput(
    outputSubscriptionId: SubscriptionId,
    onAnswer: (answer: ShellWriteAnswer) => void,
  ): ShellInput {
    this.#shellAnswers.set(outputSubscriptionId, onAnswer);
    return {
      typeKeys: (data) => {
        this.#send({ kind: "shell.keys", outputSubscriptionId, data });
      },
      pasteText: (text) => {
        this.#send({ kind: "shell.paste", outputSubscriptionId, text });
      },
      resubmit: (writes) => {
        this.#send({ kind: "shell.resubmit", outputSubscriptionId, writes });
      },
      close: () => {
        // An input already told `closed`, as a closed port tells each, has nothing left to close.
        if (this.#shellAnswers.has(outputSubscriptionId)) {
          this.#send({ kind: "shell.close", outputSubscriptionId });
        }
      },
    };
  }

  #send(request: ClientHelperWindowRequest): void {
    if (this.#port !== undefined) {
      this.#port.postMessage(request);
      return;
    }
    this.#waiting.push(request);
    this.#askForPort();
  }

  #askForPort(): void {
    if (!this.#isPortAsked) {
      this.#isPortAsked = true;
      this.#preload.openPort();
    }
  }

  #adopt(port: DaemonPort): void {
    this.#port = port;
    this.#isPortAsked = false;
    port.onmessage = (event) => {
      this.#receive(event.data as ClientHelperWindowAnswer);
    };
    port.onclose = () => {
      this.#closed(port);
    };
    port.start();
    for (const request of this.#waiting.splice(0)) {
      port.postMessage(request);
    }
  }

  #receive(answer: ClientHelperWindowAnswer): void {
    switch (answer.kind) {
      case "call.served": {
        const pending = this.#takeCall(answer.callId);
        const value = JSON.parse(answer.json) as unknown;
        pending?.resolve({
          value,
          ...(answer.attachments.length === 0 ? {} : { attachments: answer.attachments }),
          ...(answer.fileRefs === undefined ? {} : { fileRefs: answer.fileRefs }),
        });
        return;
      }
      case "call.refused":
        // The wire error itself, as the page reads a refusal by its code and data.
        this.#takeCall(answer.callId)?.reject(answer.refusal);
        return;
      case "call.unsendable":
        this.#takeCall(answer.callId)?.reject(requestUnsendable());
        return;
      case "call.failed":
        this.#takeCall(answer.callId)?.reject(new Error(answer.message));
        return;
      case "stream.opened": {
        // A subscribe answered with more than its id, as a list's carries the list, opens with it.
        const acknowledgment = JSON.parse(answer.json) as SubscribeAcknowledgmentResponse;
        const stream = this.#streams.get(answer.streamId);
        if (carriesMoreThanId(acknowledgment)) {
          stream?.deliver(acknowledgment, answer.attachments);
        } else {
          stream?.onOpened?.(acknowledgment.subscriptionId);
        }
        return;
      }
      case "stream.value":
        this.#streams
          .get(answer.streamId)
          ?.deliver(JSON.parse(answer.json) as unknown, answer.attachments, answer.fileRefs);
        return;
      case "stream.ended": {
        const stream = this.#streams.get(answer.streamId);
        this.#streams.delete(answer.streamId);
        stream?.onEnded?.(answer.end);
        return;
      }
      case "shell.writeAnswered": {
        const onAnswer = this.#shellAnswers.get(answer.outputSubscriptionId);
        if (answer.answer.kind === "closed") {
          this.#shellAnswers.delete(answer.outputSubscriptionId);
        }
        onAnswer?.(answer.answer);
        return;
      }
    }
  }

  #takeCall(callId: number): PendingCall | undefined {
    const pending = this.#calls.get(callId);
    this.#calls.delete(callId);
    return pending;
  }

  /**
   * The port closed: what waited on it fails once, each shell input is told `closed` before the
   * streams end, so a stream's end closes no input that would wait for the next helper, and a new
   * port is asked for.
   */
  #closed(port: DaemonPort): void {
    if (this.#port !== port) {
      return;
    }
    this.#port = undefined;
    const calls = [...this.#calls.values()];
    this.#calls.clear();
    const streams = [...this.#streams.values()];
    this.#streams.clear();
    // Newest first: a pane's bound input, opened after its inputs still closing, is told before
    // their close lets what the pane holds go, so nothing is sent on an input already closed.
    const shellAnswers = [...this.#shellAnswers.values()].reverse();
    this.#shellAnswers.clear();
    for (const call of calls) {
      call.reject(new Error(NOT_ANSWERING_MESSAGE));
    }
    for (const onAnswer of shellAnswers) {
      onAnswer({ kind: "closed" });
    }
    for (const stream of streams) {
      stream.onEnded?.({ reason: "failed", message: NOT_ANSWERING_MESSAGE });
    }
    this.#askForPort();
  }
}

/** The page's daemon wire, built over the preload's members and the window its ports arrive at. */
export function createDaemonPortWire(preload: DaemonPreload, page: DaemonPortWindow): DaemonWire {
  const client = new DaemonPortClient(preload, page);
  return {
    // The reply's type is the method's: the window's types and the service's share one contract.
    call: ((method: string, params: unknown) =>
      client.call(method, params)) as unknown as DaemonWire["call"],
    subscribe: (event, params, handler, onEnded, onOpened) =>
      event === DAEMON_STATUS_TOPIC
        ? preload.subscribeStatus(handler as (state: unknown) => void)
        : client.subscribe(event, params, handler as StreamDelivery, onEnded, onOpened),
    openShellInput: (outputSubscriptionId, onAnswer) =>
      client.openShellInput(outputSubscriptionId, onAnswer),
    requestStart: preload.requestStart,
    requestStop: preload.requestStop,
    requestRestart: preload.requestRestart,
    readBackups: preload.readBackups,
    requestRestore: preload.requestRestore,
    requestErase: preload.requestErase,
  };
}

/** What a stream's handler is handed for each value. */
type StreamDelivery = (
  value: unknown,
  attachments: readonly Uint8Array[],
  fileRefs?: Readonly<Record<string, FilePathRef>>,
) => void;

/** A call waiting for its answer. */
interface PendingCall {
  readonly resolve: (served: ServedDaemonCall<unknown>) => void;
  readonly reject: (failure: unknown) => void;
}

/** A stream the page holds open. */
interface OpenStream {
  readonly deliver: StreamDelivery;
  readonly onEnded: ((end: DaemonSubscriptionEnd) => void) | undefined;
  readonly onOpened: ((subscriptionId: SubscriptionId) => void) | undefined;
}

/** Whether a subscribe's acknowledgment carries more than the subscription's id. */
function carriesMoreThanId(acknowledgment: SubscribeAcknowledgmentResponse): boolean {
  return Object.keys(acknowledgment).some((key) => key !== "subscriptionId");
}
