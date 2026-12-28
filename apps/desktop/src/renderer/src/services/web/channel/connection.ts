import {
  ChannelError,
  type ChannelLinks,
  type DeviceConnection,
  type LaneFrame,
} from "@ai-sidekicks/channel";
import {
  CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS,
  validateChannelDirectPathState,
  type ChannelDirectPathState,
} from "@ai-sidekicks/contracts/channel/direct-path";
import { DEVICE_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/device";
import {
  JSONRPC_VERSION,
  CANCEL_REQUEST_METHOD,
  MAX_CALLS_IN_FLIGHT,
  MAX_CONTROL_PLANE_CALLS,
  type JsonRpcError,
} from "@ai-sidekicks/contracts/jsonrpc/message";
import {
  CONNECTION_INITIALIZE_METHOD,
  CURRENT_PROTOCOL_VERSION,
  SUPPORTED_PROTOCOL_VERSIONS,
  type ConnectionInitializeRequest,
  validateConnectionInitializeResponse,
  type ConnectionInitializeResponse,
} from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import {
  SUBSCRIPTION_CANCEL_METHOD,
  SUBSCRIPTION_NOTIFY_METHOD,
  SUBSCRIPTION_END_METHOD,
  validateSubscriptionId,
  validateSubscriptionNotifyParams,
  validateSubscriptionEndParams,
  type SubscriptionId,
} from "@ai-sidekicks/contracts/jsonrpc/streaming";
import type { DeviceId, TrustStatementHash } from "@ai-sidekicks/contracts/trust-statement";
import type { DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import type { WindowMethodDescriptor } from "#shared/daemon/method-bindings.js";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import type { ServedDaemonCall } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { SelfRevoked } from "../account/trust.js";
import { encode, Lanes, type Delivery } from "./lanes.js";

/** A lost call has no known outcome. Only keyed calls can reuse the original request. */
export class LostCall extends Error {
  public readonly sentAt: number | undefined;
  public constructor(sentAt: number | undefined) {
    super(NOT_ANSWERING_MESSAGE);
    this.sentAt = sentAt;
  }
}

/** One RPC link across relay and direct carriers. A replacement gets fresh credit,
 * ids and subscriptions. The original readers keep their own resume cursors. */
export class Connection implements DeviceConnection {
  readonly #lanes = new Lanes();
  readonly #calls = new Map<number, Request>();
  readonly #waiting = new Set<Request>();
  readonly #streams = new Map<SubscriptionId, Listener>();
  readonly #byLane = new Map<number, SubscriptionId>();
  readonly #clock: Clock;
  readonly #signal: AbortSignal;
  readonly #initialized = Promise.withResolvers<ConnectionInitializeResponse>();
  readonly #deviceId: DeviceId;
  #protocol: string | undefined;
  readonly #nextId: () => number;
  readonly #initialId: number;
  #slots = 0;
  #forwarded = 0;
  #revoking = false;
  /** A replacement connection starts with its own trusted list. */
  public acknowledgedHead: TrustStatementHash | undefined;

  /** Each direct attempt is scoped to its original initialized link. A reading
   * contains all candidates and the cumulative restart count, so only the latest
   * needs to wait while the browser applies the previous answer. */
  public readonly subscribeDirect: DeviceConnection["subscribeDirect"] = async (
    request,
    signal,
  ) => {
    await this.initialized;
    signal.throwIfAborted();
    const opening = Promise.withResolvers<SubscriptionId>();
    let latest: ChannelDirectPathState | undefined;
    let wake: PromiseWithResolvers<void> | undefined;
    let ended = false;
    function end(): void {
      ended = true;
      opening.reject(new ChannelError());
      wake?.resolve();
      signal.removeEventListener("abort", close);
    }
    const cancel = this.subscribe(
      CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS["channel.directPath.subscribe"],
      request,
      {
        opened: opening.resolve,
        deliver: (value) => {
          if (!validateChannelDirectPathState(value)) throw new ChannelError();
          latest = value;
          wake?.resolve();
        },
        end,
      },
    );
    function close(): void {
      end();
      cancel();
    }
    signal.addEventListener("abort", close, { once: true });
    async function* values(): AsyncGenerator<ChannelDirectPathState> {
      try {
        while (!ended) {
          if (latest) {
            const current = latest;
            latest = undefined;
            yield current;
          } else {
            wake = Promise.withResolvers<void>();
            await wake.promise;
            wake = undefined;
          }
        }
      } finally {
        close();
      }
    }
    return { subscriptionId: await opening.promise, values: values() };
  };

  public readonly addCandidate: DeviceConnection["addCandidate"] = async (request, signal) => {
    await this.call(
      CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS["channel.directPath.candidate.add"],
      request,
      signal,
    );
  };

  public constructor(
    deviceId: DeviceId,
    signal: AbortSignal,
    clock: Clock,
    nextId: () => number,
    onDisconnected: () => void,
  ) {
    this.#signal = signal;
    this.#clock = clock;
    this.#deviceId = deviceId;
    this.#nextId = nextId;
    this.#initialId = nextId();
    signal.addEventListener(
      "abort",
      () => {
        onDisconnected();
        this.#lanes.close();
        this.#initialized.reject(new ChannelError());
        this.#failCalls();
        this.#endStreams();
      },
      { once: true },
    );
    this.#lanes.queue(
      encode({
        jsonrpc: JSONRPC_VERSION,
        id: this.#initialId,
        method: CONNECTION_INITIALIZE_METHOD,
        params: {
          clientId: "web/" + __WEB_VERSION__,
          protocolVersion: CURRENT_PROTOCOL_VERSION,
          supportedProtocols: [...SUPPORTED_PROTOCOL_VERSIONS],
        } satisfies ConnectionInitializeRequest,
      }),
    );
  }

  public get initialized(): Promise<ConnectionInitializeResponse> {
    return this.#initialized.promise;
  }

  public receiveWindows(): number {
    let count = this.#lanes.windows();
    for (const request of this.#calls.values()) if (request.stream) count++;
    return count;
  }

  public next(signal: AbortSignal): Promise<LaneFrame> {
    return this.#lanes.next(signal);
  }

  public receive(frame: LaneFrame, signal: AbortSignal): Promise<void> {
    if (signal.aborted || this.#signal.aborted) throw new ChannelError();
    if (this.#revoking && frame.lane !== 0) return Promise.resolve();
    const delivery = this.#lanes.receive(frame);
    if (delivery) {
      if (delivery.lane === 0) this.#answer(delivery);
      else this.#notify(delivery);
    } else if (frame.kind === "abort" && frame.closesLane) {
      const id = this.#byLane.get(frame.lane);
      if (id) this.#finish(id, { reason: "failed", message: NOT_ANSWERING_MESSAGE });
    }
    return Promise.resolve();
  }

  /** Fence the application immediately. Only the final apply and its reply
   * can use this writer until the owner closes the carrier. */
  public revoke(verified: Promise<SelfRevoked>, pin: ChannelLinks): Promise<void> | undefined {
    const head = this.acknowledgedHead;
    if (!head || !this.#lanes.discardUnsent()) return;
    this.#revoking = true;
    this.#failCalls();
    this.#endStreams();
    return verified.then(async (removal) => {
      if (this.#signal.aborted) return;
      const updates = removal.forMachine(pin, head);
      if (updates)
        await this.#issue(
          DEVICE_METHOD_DESCRIPTORS["device.statement.apply"],
          updates,
          FINAL_APPLY,
        );
    });
  }

  public call<Value>(
    descriptor: WindowMethodDescriptor,
    params: unknown,
    signal?: AbortSignal,
    deadline?: number,
  ): Promise<ServedDaemonCall<Value>> {
    return this.#issue(descriptor, params, signal, undefined, deadline) as Promise<
      ServedDaemonCall<Value>
    >;
  }

  public subscribe(
    descriptor: WindowMethodDescriptor,
    params: unknown,
    listener: Listener,
  ): () => void {
    let closed = false;
    const queued = new AbortController();
    let id: SubscriptionId | undefined;
    const cancel = (): void => {
      if (!id || this.#signal.aborted) return;
      const subscriptionId = id;
      id = undefined;
      void this.#issue(
        { method: SUBSCRIPTION_CANCEL_METHOD, takesCallSlot: false },
        { subscriptionId },
      ).then(
        () => {
          // A lane aborted before its first delivery carries no subscription id.
          // The cancel reply comes after that ABORT was written.
          this.#finish(subscriptionId, { reason: "completed" });
        },
        () => undefined,
      );
    };
    const stream: Listener = {
      opened: (subscriptionId, carriesValue) => {
        id = subscriptionId;
        if (closed) cancel();
        else if (!carriesValue) listener.opened?.(subscriptionId, false);
      },
      deliver: (value, attachments) => {
        if (!closed) listener.deliver(value, attachments);
      },
      end: (end) => {
        id = undefined;
        if (!closed) {
          closed = true;
          listener.end(end);
        }
      },
    };
    void this.#issue(descriptor, params, queued.signal, stream).catch((error: unknown) => {
      if (error instanceof LostCall) stream.end({ reason: "failed", message: error.message });
      else if (error instanceof Error) stream.end({ reason: "unsendable" });
      else stream.end({ reason: "refused", refusal: error as JsonRpcError });
    });
    return () => {
      if (closed) return;
      closed = true;
      queued.abort();
      cancel();
    };
  }

  #failCalls(): void {
    for (const request of [...this.#waiting, ...this.#calls.values()]) {
      request.release();
      request.reject(new LostCall(request.sentAt));
    }
    this.#waiting.clear();
    this.#calls.clear();
    this.#forwarded = 0;
    this.#slots = 0;
  }

  #endStreams(): void {
    for (const stream of this.#streams.values())
      stream.end({ reason: "failed", message: NOT_ANSWERING_MESSAGE });
    this.#streams.clear();
    this.#byLane.clear();
  }

  #issue(
    descriptor: Pick<WindowMethodDescriptor, "method" | "takesCallSlot">,
    params: unknown,
    lifetime?: AbortSignal | typeof FINAL_APPLY,
    stream?: Listener,
    deadline?: number,
  ): Promise<ServedDaemonCall<unknown>> {
    return new Promise((resolve, reject) => {
      const final = lifetime === FINAL_APPLY;
      if (this.#signal.aborted || this.#revoking !== final || !this.#protocol)
        throw new LostCall(undefined);
      const signal = final ? undefined : lifetime;
      signal?.throwIfAborted();
      const cancel = (): void => {
        // An opening already sent may be acknowledged while closing. Consume
        // its admission and cancel by the returned subscription id instead.
        if (stream && request.id !== undefined) return;
        reject(signal?.reason);
        if (request.id === undefined) {
          this.#waiting.delete(request);
        } else {
          this.#lanes.queue(
            encode({
              jsonrpc: JSONRPC_VERSION,
              method: CANCEL_REQUEST_METHOD,
              params: { id: request.id },
            }),
          );
        }
      };
      const request: Request = {
        method: descriptor.method,
        slot: !descriptor.takesCallSlot
          ? undefined
          : descriptor.method === "controlPlane.call"
            ? "forwarded"
            : "call",
        params,
        stream,
        resolve,
        reject,
        deadline,
        release: () => signal?.removeEventListener("abort", cancel),
      };
      signal?.addEventListener("abort", cancel, { once: true });
      this.#waiting.add(request);
      this.#dispatch();
    });
  }

  #dispatch(): void {
    for (const request of this.#waiting) {
      if (
        request.slot !== undefined &&
        (this.#slots >= MAX_CALLS_IN_FLIGHT ||
          (request.slot === "forwarded" && this.#forwarded >= MAX_CONTROL_PLANE_CALLS))
      )
        continue;
      this.#waiting.delete(request);
      const id = this.#nextId();
      try {
        const now = this.#clock.now();
        if (request.deadline !== undefined && now >= request.deadline)
          throw new LostCall(undefined);
        this.#lanes.queue(
          encode({
            jsonrpc: JSONRPC_VERSION,
            method: request.method,
            id,
            params: request.params,
            protocolVersion: this.#protocol!,
          }),
        );
        request.sentAt = now;
      } catch (error) {
        request.release();
        request.reject(error);
        continue;
      }
      request.id = id;
      this.#calls.set(id, request);
      if (request.slot !== undefined) {
        this.#slots++;
        if (request.slot === "forwarded") this.#forwarded++;
      }
    }
  }

  #answer({ message, attachments }: Delivery): void {
    if (!("id" in message) || typeof message.id !== "number") throw new ChannelError();
    if (!this.#protocol) {
      if (
        message.id !== this.#initialId ||
        !("result" in message) ||
        !validateConnectionInitializeResponse(message.result) ||
        message.result.deviceId !== this.#deviceId
      )
        throw new ChannelError();
      const response = message.result;
      if (
        response.compatible &&
        !SUPPORTED_PROTOCOL_VERSIONS.some((version) => version === response.protocolVersion)
      )
        throw new ChannelError();
      this.#protocol = response.compatible ? response.protocolVersion : CURRENT_PROTOCOL_VERSION;
      this.#initialized.resolve(response);
      return;
    }
    const request = this.#calls.get(message.id);
    if (!request && this.#revoking) return;
    if (!request) throw new ChannelError();
    const stream = request.stream;
    if (stream && "result" in message) {
      const result = message.result;
      if (
        !result ||
        typeof result !== "object" ||
        !("subscriptionId" in result) ||
        !validateSubscriptionId(result.subscriptionId) ||
        this.#streams.has(result.subscriptionId)
      )
        throw new ChannelError();
      this.#lanes.admit();
      this.#streams.set(result.subscriptionId, stream);
      stream.opened?.(result.subscriptionId, Object.keys(result).length > 1);
      if (Object.keys(result).length > 1) stream.deliver(result, attachments);
    }
    this.#calls.delete(message.id);
    request.release();
    if (request.slot !== undefined) {
      this.#slots--;
      if (request.slot === "forwarded") this.#forwarded--;
    }
    if ("error" in message) request.reject(message.error);
    else request.resolve({ value: message.result, attachments });
    this.#dispatch();
  }

  #notify({ lane, message, attachments, closesLane }: Delivery): void {
    if (!("method" in message)) throw new ChannelError();
    const { method, params } = message;
    if (method === SUBSCRIPTION_NOTIFY_METHOD && validateSubscriptionNotifyParams(params)) {
      const stream = this.#bind(lane, params.subscriptionId);
      stream.deliver(params.value, attachments);
      if (closesLane) this.#finish(params.subscriptionId, { reason: "completed" });
    } else if (
      method === SUBSCRIPTION_END_METHOD &&
      validateSubscriptionEndParams(params) &&
      closesLane
    ) {
      this.#bind(lane, params.subscriptionId);
      this.#finish(
        params.subscriptionId,
        params.reason === "completed"
          ? { reason: "completed" }
          : { reason: "refused", refusal: params.error },
      );
    } else throw new ChannelError();
  }

  #bind(lane: number, id: SubscriptionId): Listener {
    const stream = this.#streams.get(id);
    const prior = this.#byLane.get(lane);
    if (
      !stream ||
      (prior !== undefined && prior !== id) ||
      (stream.lane !== undefined && stream.lane !== lane)
    )
      throw new ChannelError();
    this.#byLane.set(lane, id);
    stream.lane = lane;
    return stream;
  }

  #finish(id: SubscriptionId, end: DaemonSubscriptionEnd): void {
    const stream = this.#streams.get(id);
    if (!stream) return;
    this.#streams.delete(id);
    if (stream.lane !== undefined) this.#byLane.delete(stream.lane);
    stream.end(end);
  }
}

const FINAL_APPLY = Symbol("final apply");

interface Request {
  readonly method: string;
  /** A forwarded call takes both an ordinary slot and a control-plane slot. */
  readonly slot: "call" | "forwarded" | undefined;
  readonly params: unknown;
  readonly deadline: number | undefined;
  readonly stream: Listener | undefined;
  readonly resolve: (value: ServedDaemonCall<unknown>) => void;
  readonly reject: (reason: unknown) => void;
  readonly release: () => void;
  id?: number;
  sentAt?: number;
}

interface Listener {
  readonly opened?: (id: SubscriptionId, carriesValue: boolean) => void;
  readonly deliver: (value: unknown, attachments: readonly Uint8Array[]) => void;
  readonly end: (end: DaemonSubscriptionEnd) => void;
  lane?: number;
}
