// The page's daemon wire over its port to the client helper. A call or a stream waits while no port
// is held, and the first one asks the preload for a port. When the port closes, as it does when the
// helper exits, every call still waiting fails once and every open stream ends as failed, and a new
// local port is asked for at once. A remote port waits for a fresh selection. Stream owners reopen
// what they held from the cursors they kept; only main's `daemon.status` topic, which rides IPC,
// says whether the service can be reached. Bytes cross beside the JSON: each `Uint8Array` in the
// params is sent as a `{"$bytes": n}` member and its bytes, and a reply's or a value's bytes come
// back beside it. A request the helper did not send, one that broke its method's contract or
// carried a file token main would not swap, fails with the app's own `request-unsendable` error.
// A pane's typing into a shell rides the same port, and what it is told of its writes, the input
// handed back unsent among them, comes back by its output subscription until its input is told
// `closed`; a port that closes tells each input still open `closed`, newest first, before the
// streams end, since nothing more comes from that helper.

import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import type {
  SubscribeAcknowledgmentResponse,
  SubscriptionId,
} from "@ai-sidekicks/contracts/jsonrpc/streaming";

import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { DAEMON_PORT_MESSAGE } from "#shared/bridge-channels.js";
import { requestUnsendable, type DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import {
  canAbandonDaemonCall,
  type WindowMethodDescriptor,
  type DaemonParams,
  type DaemonResult,
  type RegisteredDaemonMethod,
} from "#shared/daemon/method-bindings.js";
import type {
  ClientHelperWindowAnswer,
  ClientHelperWindowRequest,
} from "#shared/daemon/port-message.js";
import {
  DAEMON_STATUS_TOPIC,
  NOT_ANSWERING_MESSAGE,
  remoteStatus,
  type MainProcessState,
} from "#shared/daemon/status-topic.js";
import type {
  DaemonPreload,
  DaemonWire,
  FilePathRef,
  ServedDaemonCall,
  ShellInput,
  ShellWriteAnswer,
  Unsubscribe,
} from "#shared/preload-api.js";
import { withBytesTaken } from "#shared/daemon/attachments.js";

/** The page's end of a channel to the client helper: a DOM `MessagePort`, with Electron's close. */
export interface DaemonPort {
  onmessage: ((event: { readonly data: unknown }) => void) | null;
  onclose: (() => void) | null;
  postMessage(message: ClientHelperWindowRequest): void;
  start(): void;
  close?(): void;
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
    options?: { signal: AbortSignal },
  ): void;
}

/** Each remote port stays bound to this machine, including when the helper restarts. */
export interface PortTarget {
  readonly selection: MachineConnectionSubscribeRequest;
  readonly lifetime: AbortSignal;
  report(status: MainProcessState): void;
}

/** The calls and streams one window holds over its port to the client helper. */
export class DaemonPortClient {
  readonly #target: PortTarget | undefined;
  #request: string | undefined;
  #selection: MachineConnectionSubscribeRequest | undefined;
  #opening: MachineConnectionSubscribeRequest | undefined;
  readonly #preload: Pick<DaemonPreload, "openPort">;
  #port: DaemonPort | undefined;
  #isPortAsked = false;
  /** Requests made while no port was held, sent in order once one arrives. */
  readonly #waiting = new Map<number, ClientHelperWindowRequest>();
  readonly #calls = new Map<number, PendingCall>();
  readonly #streams = new Map<number, OpenStream>();
  /** Each open shell input's listener, by the output subscription it is bound to. */
  readonly #shellAnswers = new Map<SubscriptionId, (answer: ShellWriteAnswer) => void>();
  #nextId = 0;

  public constructor(
    preload: Pick<DaemonPreload, "openPort">,
    page: DaemonPortWindow,
    target?: PortTarget,
  ) {
    this.#preload = preload;
    this.#target = target;
    page.addEventListener(
      "message",
      (event) => {
        const port = event.ports[0];
        if (
          event.source === page &&
          event.data === (target ? this.#request : DAEMON_PORT_MESSAGE) &&
          port !== undefined &&
          this.#isPortAsked
        ) {
          this.#adopt(port);
        }
      },
      target ? { signal: target.lifetime } : undefined,
    );
    if (target) {
      target.lifetime.addEventListener(
        "abort",
        () => {
          this.#isPortAsked = false;
          this.#port?.close?.();
          this.#closed(this.#port);
        },
        { once: true },
      );
      this.follow(target.selection);
    }
  }

  /** Only the selection that opened this live port owns the page's staged files. */
  public get activeSelection(): MachineConnectionSubscribeRequest | undefined {
    return this.#port ? this.#opening : undefined;
  }

  /** Reopen after loss only when a fresh verified device list admits the target. */
  public follow(selection: MachineConnectionSubscribeRequest): void {
    if (!this.#target || this.#target.lifetime.aborted) return;
    this.#selection = selection;
    if (!this.#askForPort())
      this.#target.report(remoteStatus(selection.machineId, undefined, "unreachable"));
  }

  /** An explicit retry belongs only to the current selected service. */
  public reconnect(): void {
    if (this.#port) this.#send({ kind: "machine.reconnect" });
    else if (this.#selection) this.follow(this.#selection);
  }

  /**
   * Call `method`. Resolves with the reply, its bytes and the tokens main minted for its paths;
   * rejects with the refusal in the wire's shape, the app's `request-unsendable` error when the
   * helper did not send it, or an `Error` when the helper failed it or the port closed first.
   */
  public call<M extends RegisteredDaemonMethod>(
    method: M,
    params: DaemonParams<M>,
    signal?: AbortSignal,
  ): Promise<ServedDaemonCall<DaemonResult<M>>> {
    return this.#call(method, params, signal);
  }

  /** Host services consumed by a linked computer use the same request owner. */
  public remoteCall<Value>(
    descriptor: WindowMethodDescriptor,
    params: unknown,
  ): Promise<ServedDaemonCall<Value>> {
    if (!this.#target) throw requestUnsendable();
    return this.#call(descriptor.method, params);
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
      if (this.#streams.delete(streamId) && !this.#waiting.delete(streamId)) {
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

  #call<Value>(
    method: string,
    params: unknown,
    signal?: AbortSignal,
  ): Promise<ServedDaemonCall<Value>> {
    const read = signal && canAbandonDaemonCall(method) ? signal : undefined;
    if (isReadAbandoned(read)) return Promise.reject(abandonedRead());
    const attachments: Uint8Array[] = [];
    const body = withBytesTaken(params, attachments);
    const callId = this.#nextId++;
    const { promise, resolve, reject } = Promise.withResolvers<ServedDaemonCall<unknown>>();
    const cancel = (): void => {
      const pending = this.#takeCall(callId);
      if (!pending) return;
      pending.reject(abandonedRead());
      // A queued call has no port. Never queue its cancel or forward it to a new helper.
      try {
        pending.port?.postMessage({ kind: "call.cancel", callId });
      } catch {
        // A port closing at the same time releases its own calls in the helper.
      }
    };
    this.#calls.set(callId, {
      resolve,
      reject,
      release: () => read?.removeEventListener("abort", cancel),
    });
    read?.addEventListener("abort", cancel, { once: true });
    if (isReadAbandoned(read)) cancel();
    else this.#send({ kind: "call", callId, method, params: body, attachments });
    // The window and the service share the generated result type for this method.
    return promise as Promise<ServedDaemonCall<Value>>;
  }

  #send(request: ClientHelperWindowRequest): void {
    if (this.#port !== undefined) {
      this.#post(this.#port, request);
      return;
    }
    const id =
      request.kind === "call"
        ? request.callId
        : request.kind === "stream.open"
          ? request.streamId
          : this.#nextId++;
    this.#waiting.set(id, request);
    if (this.#isPortAsked || (!this.#target && this.#askForPort())) return;
    this.#waiting.delete(id);
    const failure = new Error(NOT_ANSWERING_MESSAGE);
    if (request.kind === "call") {
      this.#takeCall(id)?.reject(failure);
      return;
    }
    if (request.kind === "stream.open") this.#streams.delete(id);
    throw failure;
  }

  #post(port: DaemonPort, request: ClientHelperWindowRequest): void {
    if (request.kind !== "call") {
      port.postMessage(request);
      return;
    }
    const pending = this.#calls.get(request.callId);
    if (!pending) return;
    pending.port = port;
    try {
      port.postMessage(request);
    } catch {
      this.#takeCall(request.callId)?.reject(requestUnsendable());
    }
  }

  #askForPort(): boolean {
    if (this.#target?.lifetime.aborted) return false;
    if (this.#isPortAsked || this.#port) return true;
    this.#isPortAsked = true;
    try {
      if (this.#target) {
        if (!this.#selection) throw requestUnsendable();
        this.#request = crypto.randomUUID();
        this.#opening = this.#selection;
        this.#preload.openPort({ selection: this.#selection, requestId: this.#request });
      } else this.#preload.openPort();
      return true;
    } catch {
      this.#isPortAsked = false;
      return false;
    }
  }

  #adopt(port: DaemonPort): void {
    if (!this.#isPortAsked) {
      if (port !== this.#port) port.close?.();
      return;
    }
    this.#port = port;
    this.#isPortAsked = false;
    port.onmessage = (event) => {
      if (this.#port === port) this.#receive(event.data as ClientHelperWindowAnswer);
    };
    port.onclose = () => {
      this.#closed(port);
    };
    port.start();
    for (const [id, request] of this.#waiting) {
      if (this.#port !== port) return;
      this.#waiting.delete(id);
      this.#post(port, request);
    }
  }

  #receive(answer: ClientHelperWindowAnswer): void {
    switch (answer.kind) {
      case "machine.status":
        if (
          answer.status.remote === undefined ||
          answer.status.remote.machineId === this.#target?.selection.machineId
        ) {
          if (answer.status.connection.kind === "connected") this.#opening = undefined;
          this.#target?.report(answer.status);
        }
        return;
      case "call.served": {
        const pending = this.#takeCall(answer.callId);
        if (!pending) return;
        try {
          pending.resolve({
            value: JSON.parse(answer.json) as unknown,
            ...(answer.attachments.length === 0 ? {} : { attachments: answer.attachments }),
            ...(answer.fileRefs === undefined ? {} : { fileRefs: answer.fileRefs }),
          });
        } catch {
          pending.reject(new Error(NOT_ANSWERING_MESSAGE));
        }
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
        const stream = this.#streams.get(answer.streamId);
        if (!stream) return;
        const acknowledgment = JSON.parse(answer.json) as SubscribeAcknowledgmentResponse;
        if (carriesMoreThanId(acknowledgment)) {
          stream.deliver(acknowledgment, answer.attachments);
        } else {
          stream.onOpened?.(acknowledgment.subscriptionId);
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
    this.#waiting.delete(callId);
    pending?.release();
    return pending;
  }

  /**
   * The port closed: what waited on it fails once, each shell input is told `closed` before the
   * streams end, so a stream's end closes no input that would wait for the next helper, and a new
   * port is asked for.
   */
  #closed(port: DaemonPort | undefined): void {
    if (this.#port !== port) {
      return;
    }
    this.#port = undefined;
    if (port) {
      port.onclose = null;
      port.onmessage = null;
    }
    const changed =
      this.#opening &&
      this.#selection &&
      this.#opening.statementHead !== this.#selection.statementHead;
    this.#opening = undefined;
    if (this.#target)
      this.#target.report(remoteStatus(this.#target.selection.machineId, undefined, "unreachable"));
    this.#waiting.clear();
    for (const callId of this.#calls.keys()) {
      this.#takeCall(callId)?.reject(new Error(NOT_ANSWERING_MESSAGE));
    }
    const streams = [...this.#streams.values()];
    this.#streams.clear();
    // Newest first: a pane's bound input, opened after its inputs still closing, is told before
    // their close lets what the pane holds go, so nothing is sent on an input already closed.
    const shellAnswers = [...this.#shellAnswers.values()].reverse();
    this.#shellAnswers.clear();
    for (const onAnswer of shellAnswers) {
      onAnswer({ kind: "closed" });
    }
    for (const stream of streams) {
      stream.onEnded?.({ reason: "failed", message: NOT_ANSWERING_MESSAGE });
    }
    if (!this.#target || changed) this.#askForPort();
  }
}

/** The page's daemon wire, built over the preload's members and the window its ports arrive at. */
export function createDaemonPortWire(preload: DaemonPreload, page: DaemonPortWindow): DaemonWire {
  const client = new DaemonPortClient(preload, page);
  return {
    call: client.call.bind(client),
    subscribe: (event, params, handler, onEnded, onOpened) =>
      event === DAEMON_STATUS_TOPIC
        ? preload.subscribeStatus(handler as (state: unknown) => void)
        : client.subscribe(event, params, handler as StreamDelivery, onEnded, onOpened),
    openShellInput: (outputSubscriptionId, onAnswer) =>
      client.openShellInput(outputSubscriptionId, onAnswer),
    requestStart: preload.requestStart,
    requestStop: preload.requestStop,
    requestRestart: preload.requestRestart,
    readBackups: async (folder, signal) => {
      if (isReadAbandoned(signal)) throw abandonedRead();
      const requestId = crypto.randomUUID();
      const cancel = (): void => {
        void preload.cancelBackupRead(requestId).catch((error: unknown) => {
          console.error("The offline backup listing could not be canceled", error);
        });
      };
      signal?.addEventListener("abort", cancel, { once: true });
      try {
        return await preload.readBackups(requestId, folder);
      } finally {
        signal?.removeEventListener("abort", cancel);
      }
    },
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
  readonly release: () => void;
  port?: DaemonPort;
}

function abandonedRead(): Error {
  return new DOMException("The read was closed.", "AbortError");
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
