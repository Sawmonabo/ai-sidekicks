// Share a client across windows, checking each port's methods and withdrawing abandoned reads.
// The addon owns the link's timers, reconnection and each shell's input queue.

import type { StreamEvent, WireReply } from "@ai-sidekicks/client-sdk";
import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ConnectionInitializeResponse } from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type {
  TerminalFlowControlUpdateRequest,
  TerminalFlowControlUpdateResponse,
} from "@ai-sidekicks/contracts/terminal";

import {
  eventFileOffers,
  replyFileOffers,
  FILE_PATH_METHODS,
  mayOfferPathsToOpen,
} from "#main/bridge/file-path/relay.js";
import { pageSafeMessage } from "#main/bridge/page-safe-message.js";
import type { DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import { canAbandonDaemonCall } from "#shared/daemon/method-bindings.js";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import { TERMINAL_OUTPUT_STREAM } from "#shared/daemon/streams.js";
import { describeFailure } from "#shared/failure-message.js";

import type {
  ClientHelperAnswer,
  ClientHelperRequest,
  ClientHelperWindowAnswer,
  ClientHelperWindowRequest,
} from "#shared/daemon/port-message.js";
import type { FilePathRef } from "#shared/preload-api.js";

import {
  desktopHandshake,
  type ClientHelperAddon,
  type ClientHelperConnectAnswer,
  type ClientHelperDaemonClient,
} from "./addon.js";
import { Channel, type HeldCall, HeldStream } from "./channel.js";
import { ConnectionShells, type FlowTelling } from "./connection-shells.js";
import type {
  ClientHelperHandshake,
  ClientHelperLinkState,
  ClientHelperToMainMessage,
  MainToClientHelperMessage,
} from "./messages.js";
import { requestRefusal } from "./method-allowlist.js";
import { PageRequests } from "./page-requests.js";
import { answerServiceAsk } from "./service-asks.js";
import { ShellInputs, type FollowedShell } from "./shell-inputs.js";
import { describeIssues, describeRefusal, wireErrorOf } from "./wire-error.js";
import { isOpenedTwice, readFlowUpdate, readWindowRequest } from "./window-request.js";

const FLOW_CONTROL_METHOD = "terminal.flowControl.update";

/** The reply a window gets for a flow update that changes nothing the daemon holds. */
const FLOW_CONTROL_TAKEN_JSON = JSON.stringify({
  accepted: true,
} satisfies TerminalFlowControlUpdateResponse);

/** A window's port as the helper serves it: Electron's `MessagePortMain`. */
export interface ClientHelperWindowPort {
  on(event: "message", listener: (messageEvent: { data: unknown }) => void): unknown;
  on(event: "close", listener: () => void): unknown;
  postMessage(message: ClientHelperWindowAnswer): void;
  start(): void;
  close(): void;
}

/** The helper's port to main: Electron's `ParentPort` in the utility process. */
export interface ClientHelperParentPort {
  on(
    event: "message",
    listener: (messageEvent: {
      data: MainToClientHelperMessage;
      ports: readonly ClientHelperWindowPort[];
    }) => void,
  ): unknown;
  postMessage(message: ClientHelperToMainMessage): void;
}

/** Serves main and every window main hands a port for, on one connection through `addon`. */
export function serveClientHelper(
  parentPort: ClientHelperParentPort,
  addon: ClientHelperAddon,
): void {
  const helper = new ClientHelper(parentPort, addon);
  parentPort.on("message", ({ data, ports }) => {
    helper.receiveFromMain(data, ports);
  });
  parentPort.postMessage({
    kind: "helper.started",
    flushWaitMs: addon.DAEMON_FLUSH_WAIT_MS,
  });
}

/**
 * Where the link stands for a request: the client, the wire's error a failed connect answers every
 * request with, or closed by main, which fails every request until the next connect.
 */
type LinkOutcome =
  | { readonly client: ClientHelperDaemonClient }
  | { readonly error: JsonRpcError }
  | { readonly isClosed: true };

/** The link main closed. */
const CLOSED_LINK: LinkOutcome = Object.freeze({ isClosed: true as const });

/** A file-path answer from main, by the kind the helper waits for. */
type FilePathAnswer = Extract<MainToClientHelperMessage, { readonly kind: `filePaths.${string}` }>;

/** The helper's state: the link, main's channel, and the asks main has yet to answer. */
class ClientHelper {
  readonly #parentPort: ClientHelperParentPort;
  readonly #addon: ClientHelperAddon;
  readonly #mainChannel: Channel;
  /** The connect requests wait on while none has settled since main last asked for one. */
  readonly #pendingLink = new Set<(outcome: LinkOutcome) => void>();
  #linkOutcome: LinkOutcome | undefined;
  #linkGeneration: number | undefined;
  #deviceId: ConnectionInitializeResponse["deviceId"] | undefined;
  readonly #asks = new Map<number, (answer: FilePathAnswer | undefined) => void>();
  readonly #pageRequests = new PageRequests((request) => {
    this.#parentPort.postMessage(request);
  });
  #nextAskId = 0;
  #nextAddonCallId = 0;
  readonly #activeAddonCallIds = new Set<number>();
  readonly #shells = new ConnectionShells<Channel>((update, telling) => {
    void this.#tellFlowControl(update, telling);
  });
  readonly #shellInputs = new ShellInputs<Channel>((message) => {
    this.#parentPort.postMessage({ kind: "shellWrite.failed", message });
  });

  public constructor(parentPort: ClientHelperParentPort, addon: ClientHelperAddon) {
    this.#parentPort = parentPort;
    this.#addon = addon;
    this.#mainChannel = new Channel(undefined, (answer) => {
      parentPort.postMessage(answer);
    });
  }

  /** Acts on one message from main; a window's port arrives in `ports`. */
  public receiveFromMain(
    message: MainToClientHelperMessage,
    ports: readonly ClientHelperWindowPort[],
  ): void {
    switch (message.kind) {
      case "page.answered":
        this.#pageRequests.settle(message);
        return;
      case "link.connect":
        void this.#connect(message);
        return;
      case "link.close":
        void this.#closeLink();
        return;
      case "window.port":
        for (const port of ports) {
          this.#serveWindow(message.windowId, port);
        }
        return;
      case "daemon.readStatusFile":
      case "daemon.readManualStop":
      case "daemon.startScheduled":
      case "daemon.loginAgent":
      case "daemon.whileSignedOut":
      case "banner.withdraw":
      case "daemon.end":
      case "daemon.endProcess":
      case "daemon.waitForErase":
      case "process.identityRead":
        void answerServiceAsk(this.#addon, message).then((answer) => {
          this.#parentPort.postMessage(answer);
        });
        return;
      case "filePaths.swapped":
      case "filePaths.swapRefused":
      case "filePaths.minted": {
        const settle = this.#asks.get(message.askId);
        this.#asks.delete(message.askId);
        settle?.(message);
        return;
      }
      default:
        this.#receive(this.#mainChannel, message);
    }
  }

  async #connect({
    generation,
    lastStop,
    presentsToken,
    waitsForStart,
  }: Extract<MainToClientHelperMessage, { kind: "link.connect" }>): Promise<void> {
    if (this.#linkGeneration !== undefined) return;
    this.#linkGeneration = generation;
    this.#linkOutcome = undefined;
    this.#shells.forgetConnection();
    this.#shellInputs.forgetClient();
    const isCurrent = (): boolean => generation === this.#linkGeneration;
    let isReconnecting = false;
    const onState = (state: ClientHelperLinkState): void => {
      if (!isCurrent()) return;
      if (state !== "quiet" && state !== "open") {
        // A fast reopen can overtake the loss. Forget each old socket once, so an update
        // queued while reconnecting is not sent twice.
        if (!isReconnecting) {
          this.#pageRequests.close();
          this.#shells.forgetConnection();
        }
        isReconnecting = typeof state === "string";
        if (
          typeof state === "object" &&
          !state.reopened.restartOnly &&
          "client" in (this.#linkOutcome ?? {})
        ) {
          this.#shells.tellUntold();
        }
      }
      this.#parentPort.postMessage({ kind: "link.state", generation, state });
    };
    let connected: ClientHelperConnectAnswer | undefined;
    let handshake: ClientHelperHandshake | undefined;
    try {
      connected = await (waitsForStart
        ? this.#addon.instance.waitForDaemon(
            presentsToken,
            onState,
            (details) => {
              if (isCurrent()) {
                this.#parentPort.postMessage({ kind: "link.repairing", generation, details });
              }
            },
            lastStop,
          )
        : this.#addon.instance.connect(presentsToken, onState, lastStop));
      if (isCurrent() && connected.client !== undefined) {
        handshake = desktopHandshake(connected);
        this.#pageRequests.register(connected.client, isCurrent);
      }
    } catch (failure) {
      if (!isCurrent()) return;
      this.#linkGeneration = undefined;
      this.#addon.instance.cancelLink();
      this.#pageRequests.close();
      const error = { code: JsonRpcErrorCode.InternalError, message: describeFailure(failure) };
      this.#parentPort.postMessage({
        kind: "link.connectFailed",
        generation,
        error,
        isNotListening: false,
      });
      this.#settleLink({ error });
      await connected?.client?.close();
      return;
    }
    if (!isCurrent()) {
      // Main closed the link while this connect ran: its client goes unused.
      await connected.client?.close();
      return;
    }
    if (connected.client === undefined || handshake === undefined) {
      this.#linkGeneration = undefined;
      const error = wireErrorOf(connected.error);
      this.#parentPort.postMessage({
        kind: "link.connectFailed",
        generation,
        isNotListening: connected.isNotListening,
        error,
        ...(connected.cannotStart === undefined ? {} : { cannotStart: connected.cannotStart }),
      });
      this.#settleLink({ error });
      return;
    }
    const { initializeResponse } = handshake;
    if (this.#deviceId !== undefined && this.#deviceId !== initializeResponse.deviceId) {
      this.#shells.forgetDevice();
    }
    this.#deviceId = initializeResponse.deviceId;
    this.#parentPort.postMessage({ kind: "link.connected", generation, handshake });
    this.#settleLink({ client: connected.client });
    if (!connected.restartOnly) this.#shells.tellUntold();
  }

  /**
   * Sends the connection's own flow update, after the connect under way and the calls waiting on
   * it; a failure puts back what the daemon was told and is told to main, which logs it.
   */
  async #tellFlowControl(
    update: TerminalFlowControlUpdateRequest,
    telling: FlowTelling,
  ): Promise<void> {
    const link = await this.#link();
    // With no link up the daemon holds nothing for this connection; the next one is told.
    if (!("client" in link) || link !== this.#linkOutcome) {
      return;
    }
    let message: string;
    const addonCallId = this.#takeAddonCallId();
    try {
      const { error, unsentRefusal } = await link.client.call(
        addonCallId,
        FLOW_CONTROL_METHOD,
        JSON.stringify(update),
        [],
      );
      const failure = error ?? unsentRefusal;
      if (failure === undefined) {
        return;
      }
      message = wireErrorOf(failure).message;
    } catch (failure) {
      message = describeFailure(failure);
    } finally {
      this.#activeAddonCallIds.delete(addonCallId);
    }
    telling.putBack();
    this.#parentPort.postMessage({ kind: "flowControl.failed", message });
  }

  /**
   * Closes the link: a client held ends with every call and stream on it, a connect under way is
   * dropped, and later requests fail until the next connect.
   */
  async #closeLink(): Promise<void> {
    this.#pageRequests.close();
    const outcome = this.#linkOutcome;
    this.#linkGeneration = undefined;
    this.#addon.instance.cancelLink();
    this.#settleLink(CLOSED_LINK);
    for (const settle of this.#asks.values()) settle(undefined);
    this.#asks.clear();
    if (outcome && "client" in outcome) await outcome.client.close();
  }

  #settleLink(outcome: LinkOutcome): void {
    this.#linkOutcome = outcome;
    for (const settle of this.#pendingLink) settle(outcome);
    this.#pendingLink.clear();
  }

  /** The link a request goes over: the one settled, or the connect under way. */
  #link(signal?: AbortSignal): Promise<LinkOutcome> {
    if (this.#linkOutcome !== undefined) return Promise.resolve(this.#linkOutcome);
    const device = this.#deviceId;
    return new Promise((resolve) => {
      const cancel = (): void => {
        this.#pendingLink.delete(settle);
        resolve(CLOSED_LINK);
      };
      const settle = (link: LinkOutcome): void => {
        signal?.removeEventListener("abort", cancel);
        resolve(device !== undefined && this.#deviceId !== device ? CLOSED_LINK : link);
      };
      this.#pendingLink.add(settle);
      signal?.addEventListener("abort", cancel, { once: true });
    });
  }

  #serveWindow(windowId: number, port: ClientHelperWindowPort): void {
    const channel = new Channel(windowId, (answer) => {
      port.postMessage(answer);
    });
    this.#shellInputs.addWindow(channel, (answer) => {
      port.postMessage(answer);
    });
    port.on("message", ({ data }) => {
      if (channel.isClosed) return;
      const request = readWindowRequest(data);
      const refusal =
        request === undefined || isOpenedTwice(channel, request)
          ? "The window sent a message that is not a daemon request, or reused an open id."
          : this.#serveWindowRequest(channel, request);
      if (refusal !== undefined) {
        this.#parentPort.postMessage({ kind: "window.portDropped", windowId, reason: refusal });
        port.close();
        this.#closeChannel(channel);
      }
    });
    port.on("close", () => {
      this.#closeChannel(channel);
    });
    port.start();
  }

  /** Serves one of a window's requests; answers why the client refused writes it sent again. */
  #serveWindowRequest(channel: Channel, request: ClientHelperWindowRequest): string | undefined {
    switch (request.kind) {
      case "shell.keys":
      case "shell.paste":
      case "shell.resubmit":
        return this.#shellInputs.take(channel, request);
      case "shell.close":
        this.#shellInputs.release(channel, request.outputSubscriptionId);
        return undefined;
      default:
        this.#receive(channel, request);
        return undefined;
    }
  }

  #receive(channel: Channel, request: ClientHelperRequest): void {
    switch (request.kind) {
      case "call":
        void this.#call(channel, request);
        return;
      case "call.cancel":
        channel.cancelCall(request.callId);
        return;
      case "stream.open":
        void this.#openStream(channel, request);
        return;
      case "stream.close":
        this.#closeStream(channel, request.streamId);
        return;
    }
  }

  async #call(
    channel: Channel,
    request: Extract<ClientHelperRequest, { readonly kind: "call" }>,
  ): Promise<void> {
    const { callId, method } = request;
    const refusal = requestRefusal(channel.kind, method, false);
    if (refusal !== undefined) {
      channel.post({ kind: "call.refused", callId, refusal });
      return;
    }
    const held: HeldCall = {
      method,
      canAbandon: canAbandonDaemonCall(method),
      lifetime: new AbortController(),
    };
    channel.calls.set(callId, held);
    const params = request.params;
    if (method === FLOW_CONTROL_METHOD) {
      const update = readFlowUpdate(request);
      if (!update) {
        this.#logUnsent(method, "The shell flow update was invalid.");
        channel.settleCall(callId, held, { kind: "call.unsendable", callId });
        return;
      }
      const telling = this.#shells.declareFlow(channel, update);
      if (telling === undefined) {
        channel.settleCall(callId, held, {
          kind: "call.served",
          callId,
          json: FLOW_CONTROL_TAKEN_JSON,
          attachments: [],
        });
        return;
      }
      const flowParams = { ...update, paused: telling.paused };
      const link = await this.#link(held.lifetime.signal);
      const answer = await this.#callOverLink(channel, request, held, link, flowParams, undefined);
      // An update the daemon did not take leaves it holding what it was told before.
      if (answer?.kind !== "call.served") {
        telling.putBack();
      }
      return;
    }
    const opening = this.#link(held.lifetime.signal);
    const swap = await this.#swap(channel, method, params, held.lifetime.signal);
    if (channel.calls.get(callId) !== held) return;
    if (swap?.kind === "filePaths.swapRefused") {
      // The link may still be opening.
      held.lifetime.abort();
      channel.settleCall(callId, held, { kind: "call.unsendable", callId });
      return;
    }
    await this.#callOverLink(
      channel,
      request,
      held,
      await opening,
      swap?.params ?? params,
      swap?.readsReply ? swap.askId : undefined,
    );
  }

  async #swap(channel: Channel, method: string, params: unknown, signal: AbortSignal) {
    if (channel.windowId === undefined || !FILE_PATH_METHODS.has(method)) return undefined;
    const swap = await this.#askMain<"filePaths.swapped" | "filePaths.swapRefused">(
      {
        kind: "filePaths.swap",
        askId: this.#nextAskId++,
        windowId: channel.windowId,
        method,
        params,
      },
      signal,
    );
    if (!signal.aborted && swap?.kind === "filePaths.swapRefused") {
      this.#logUnsent(
        method,
        `The file paths of ${method} were refused${describeIssues(swap.issues)}`,
      );
    }
    return swap;
  }

  /** Sends one call once the link settles; answers what it told the asker, if anything. */
  async #callOverLink(
    channel: Channel,
    request: Extract<ClientHelperRequest, { readonly kind: "call" }>,
    held: HeldCall,
    link: LinkOutcome,
    params: unknown,
    replyAsk: number | undefined,
  ): Promise<ClientHelperAnswer | undefined> {
    const { callId, method } = request;
    if (channel.calls.get(callId) !== held) return undefined;
    const failed = { kind: "call.failed", callId, message: NOT_ANSWERING_MESSAGE } as const;
    if ("isClosed" in link || link !== this.#linkOutcome || !channel.admits(method, params)) {
      channel.settleCall(callId, held, failed);
      return failed;
    }
    if ("error" in link) {
      const refused = { kind: "call.refused", callId, refusal: link.error } as const;
      channel.settleCall(callId, held, refused);
      return refused;
    }
    const addonCallId = this.#takeAddonCallId();
    let answer: ClientHelperAnswer;
    try {
      const outcome = link.client.call(
        addonCallId,
        method,
        JSON.stringify(params),
        request.attachments.map(bufferOf),
        channel.kind === "main" && method === "daemon.status.read",
      );
      held.addon = { client: link.client, callId: addonCallId };
      const { reply, error, unsentRefusal } = await outcome;
      if (channel.calls.get(callId) !== held) return undefined;
      delete held.addon;
      // A dispatched write still owes this call its receipt if the stream has ended.
      if (held.canAbandon && (link !== this.#linkOutcome || !channel.admits(method, params))) {
        answer = failed;
      } else if (unsentRefusal !== undefined) {
        this.#logUnsent(method, describeRefusal(wireErrorOf(unsentRefusal)));
        answer = { kind: "call.unsendable", callId };
      } else if (reply === undefined) {
        answer = { kind: "call.refused", callId, refusal: wireErrorOf(error) };
      } else {
        const served = await this.#served(channel, callId, held, params, reply, replyAsk);
        answer = held.canAbandon && link !== this.#linkOutcome ? failed : served;
      }
    } catch (failure) {
      answer = {
        kind: "call.failed",
        callId,
        message: pageSafeMessage(failure, NOT_ANSWERING_MESSAGE),
      };
    } finally {
      this.#activeAddonCallIds.delete(addonCallId);
    }
    if (held.canAbandon && !channel.admits(method, params)) answer = failed;
    channel.settleCall(callId, held, answer);
    return answer;
  }

  /** Tells main's log why a request to `method` was not sent; the asker never hears it. */
  #logUnsent(method: string, reason: string): void {
    this.#parentPort.postMessage({ kind: "request.unsendableReason", method, message: reason });
  }

  #takeAddonCallId(): number {
    // The addon's u32 can wrap while an earlier call or its cancellation still awaits an answer.
    let addonCallId: number;
    do {
      addonCallId = this.#nextAddonCallId;
      this.#nextAddonCallId = (addonCallId + 1) % 2 ** 32;
    } while (this.#activeAddonCallIds.has(addonCallId));
    this.#activeAddonCallIds.add(addonCallId);
    return addonCallId;
  }

  /** A page needs no request swap. Ask main only when the page offers a file. */
  async #served(
    channel: Channel,
    callId: number,
    held: HeldCall,
    params: unknown,
    reply: WireReply,
    replyAsk: number | undefined,
  ): Promise<ClientHelperAnswer> {
    const { method, lifetime } = held;
    const served = {
      kind: "call.served",
      callId,
      json: reply.json,
      attachments: reply.attachments,
    } as const;
    if (channel.windowId === undefined) {
      return served;
    }
    if (replyAsk === undefined) {
      if (mayOfferPathsToOpen(method, reply.json)) {
        const fileRefs = await this.#mintEventPaths(
          channel.windowId,
          method,
          params,
          reply.json,
          lifetime.signal,
        );
        return { ...served, fileRefs };
      }
      return served;
    }
    const minted = await this.#askMain<"filePaths.minted">(
      {
        kind: "filePaths.mint",
        askId: replyAsk,
        windowId: channel.windowId,
        method,
        params,
        value: replyFileOffers(method, JSON.parse(reply.json)),
      },
      lifetime.signal,
    );
    return minted ? { ...served, fileRefs: minted.fileRefs } : served;
  }

  async #openStream(
    channel: Channel,
    request: Extract<MainToClientHelperMessage, { readonly kind: "stream.open" }>,
  ): Promise<void> {
    const { streamId, method } = request;
    const refusal = requestRefusal(channel.kind, method, true, request.params);
    if (refusal !== undefined) {
      channel.post({ kind: "stream.ended", streamId, end: { reason: "refused", refusal } });
      return;
    }
    const held = new HeldStream(method, request.params);
    channel.streams.set(streamId, held);
    const opening = this.#link(held.lifetime.signal);
    const swap = await this.#swap(channel, method, request.params, held.lifetime.signal);
    if (channel.streams.get(streamId) !== held) return;
    if (swap?.kind === "filePaths.swapRefused") {
      this.#endStream(channel, streamId, held, { reason: "unsendable" });
      return;
    }
    const link = await opening;
    if (channel.streams.get(streamId) !== held) return;
    const lost: DaemonSubscriptionEnd = { reason: "failed", message: NOT_ANSWERING_MESSAGE };
    if ("isClosed" in link || link !== this.#linkOutcome) {
      this.#endStream(channel, streamId, held, lost);
      return;
    }
    if ("error" in link) {
      this.#endStream(channel, streamId, held, { reason: "refused", refusal: link.error });
      return;
    }
    try {
      const opened = await link.client.subscribe(
        method,
        JSON.stringify(swap?.params ?? request.params),
        request.attachments.map(bufferOf),
        (event) => {
          if (channel.streams.get(streamId) !== held) return;
          if (held.accept(event)) void this.#deliver(channel, streamId, held);
        },
        channel.kind === "main" ? JSON.stringify(request.restartIdentity) : undefined,
      );
      if (channel.streams.get(streamId) !== held || link !== this.#linkOutcome) {
        if (opened.streamId !== undefined) link.client.cancelStream(opened.streamId);
        this.#endStream(channel, streamId, held, lost);
        return;
      }
      if (opened.unsentRefusal !== undefined) {
        this.#logUnsent(method, describeRefusal(wireErrorOf(opened.unsentRefusal)));
        this.#endStream(channel, streamId, held, { reason: "unsendable" });
        return;
      }
      if (opened.streamId === undefined || opened.acknowledgment === undefined) {
        this.#endStream(channel, streamId, held, {
          reason: "refused",
          refusal: wireErrorOf(opened.error),
        });
        return;
      }
      held.addon = { client: link.client, streamId: opened.streamId };
      held.acknowledge(opened.acknowledgment.json);
      if (method === TERMINAL_OUTPUT_STREAM) {
        // The addon opened the stream on params its contract admits, which name the shell.
        const shell = request.params as FollowedShell;
        this.#shellInputs.follow(channel, held, shell, opened.acknowledgment.json, link.client);
      }
      channel.post({
        kind: "stream.opened",
        streamId,
        json: opened.acknowledgment.json,
        attachments: opened.acknowledgment.attachments,
      });
      held.isOpened = true;
      if (held.current) void this.#deliver(channel, streamId, held);
    } catch (failure) {
      this.#failStream(channel, streamId, held, failure);
    }
  }

  /** Drain in order, waiting only for a frame that offers a file to open. */
  async #deliver(channel: Channel, streamId: number, held: HeldStream): Promise<void> {
    const windowId = channel.windowId;
    try {
      while (held.current && this.#holdsStream(channel, streamId, held)) {
        const event = held.current;
        const value = event.value;
        let refs: Readonly<Record<string, FilePathRef>> | undefined;
        if (windowId !== undefined && value && mayOfferPathsToOpen(held.method, value.json)) {
          refs = await this.#mintEventPaths(
            windowId,
            held.method,
            held.params,
            value.json,
            held.lifetime.signal,
          );
          if (!this.#holdsStream(channel, streamId, held)) return;
        }
        this.#tell(channel, streamId, held, event, refs);
        held.advance();
      }
      // The owner retries from the last delivered value. An end before the first value can
      // leave it waiting for a reconnect even though this link is healthy.
      if (held.hasOverflowed && this.#holdsStream(channel, streamId, held)) {
        this.#endStream(channel, streamId, held, {
          reason: "refused",
          refusal: {
            code: JsonRpcErrorCode.InternalError,
            message: "Live updates arrived faster than they could be delivered.",
          },
        });
        this.#cancelAddonStream(held);
      }
    } catch (failure) {
      this.#failStream(channel, streamId, held, failure);
    }
  }

  #failStream(channel: Channel, streamId: number, held: HeldStream, failure: unknown): void {
    if (channel.streams.get(streamId) !== held) return;
    this.#endStream(channel, streamId, held, {
      reason: "failed",
      message: pageSafeMessage(failure, NOT_ANSWERING_MESSAGE),
    });
    this.#cancelAddonStream(held);
  }

  #holdsStream(channel: Channel, streamId: number, held: HeldStream): boolean {
    if (channel.streams.get(streamId) !== held) return false;
    const link = this.#linkOutcome;
    if (link && "client" in link && held.addon?.client === link.client) return true;
    this.#endStream(channel, streamId, held, { reason: "failed", message: NOT_ANSWERING_MESSAGE });
    return false;
  }

  /** Main's tokens for the paths in a stream frame or page. */
  async #mintEventPaths(
    windowId: number,
    method: string,
    params: unknown,
    json: string,
    signal: AbortSignal,
  ): Promise<Readonly<Record<string, FilePathRef>>> {
    const value = eventFileOffers(method, JSON.parse(json));
    if (value === undefined) return {};
    const minted = await this.#askMain<"filePaths.minted">(
      {
        kind: "filePaths.mint",
        askId: this.#nextAskId++,
        windowId,
        method,
        params,
        value,
      },
      signal,
    );
    return minted?.fileRefs ?? {};
  }

  /** Tells the asker one stream event, with the tokens main minted for a frame's paths. */
  #tell(
    channel: Channel,
    streamId: number,
    held: HeldStream,
    event: StreamEvent,
    fileRefs: Readonly<Record<string, FilePathRef>> | undefined,
  ): void {
    if (event.isEnd) {
      this.#endStream(
        channel,
        streamId,
        held,
        event.error === undefined
          ? { reason: "completed" }
          : { reason: "refused", refusal: wireErrorOf(event.error) },
      );
      return;
    }
    if (event.value !== undefined) {
      channel.post({
        kind: "stream.value",
        streamId,
        json: event.value.json,
        attachments: event.value.attachments,
        ...(fileRefs === undefined || Object.keys(fileRefs).length === 0 ? {} : { fileRefs }),
      });
    }
  }

  /**
   * Tells the asker at once how a stream it still holds ended, and closes its pane's input, which
   * hands back later what it held, for the pane to send again on the stream it opens next.
   */
  #endStream(
    channel: Channel,
    streamId: number,
    held: HeldStream,
    end: DaemonSubscriptionEnd,
  ): void {
    if (!channel.releaseStream(streamId, held) || channel.isClosed) return;
    channel.post({ kind: "stream.ended", streamId, end });
    this.#shellInputs.forget(channel, held);
  }

  #closeStream(channel: Channel, streamId: number): void {
    const held = channel.releaseStream(streamId);
    if (held) this.#cancelOnceFinished(channel, held);
  }

  /**
   * Cancels a stream the window let go of once its pane's queued writes have left, since a write
   * names the stream's subscription; the pane's finish never rejects, logging its failure, so the
   * stream is canceled either way.
   */
  #cancelOnceFinished(channel: Channel, held: HeldStream): void {
    const finishing = this.#shellInputs.finish(channel, held);
    if (finishing === undefined) {
      this.#cancelAddonStream(held);
    } else {
      void finishing.then(() => {
        this.#cancelAddonStream(held);
      });
    }
  }

  /** Cancels a stream at the addon once it has an id; one still opening is canceled as it opens. */
  #cancelAddonStream(held: HeldStream): void {
    held.addon?.client.cancelStream(held.addon.streamId);
  }

  /**
   * A window's port closed. Release its reads, resume a shell it alone was behind on, and
   * cancel each stream once its pane's queued writes have left.
   */
  #closeChannel(channel: Channel): void {
    if (channel.isClosed) {
      return;
    }
    channel.isClosed = true;
    this.#shells.forgetAsker(channel);
    for (const callId of channel.calls.keys()) channel.cancelCall(callId);
    for (const streamId of channel.streams.keys()) this.#closeStream(channel, streamId);
    this.#shellInputs.removeWindow(channel);
  }

  /**
   * Sends main one file-path ask and resolves with its answer, of the kinds `Kind` names: main
   * answers a swap with `swapped` or `swapRefused` and a mint with `minted`.
   */
  async #askMain<Kind extends FilePathAnswer["kind"]>(
    ask: Extract<ClientHelperToMainMessage, { readonly kind: `filePaths.${string}` }>,
    signal: AbortSignal,
  ): Promise<Extract<FilePathAnswer, { readonly kind: Kind }> | undefined> {
    if (signal.aborted) return undefined;
    const answered = Promise.withResolvers<
      Extract<FilePathAnswer, { readonly kind: Kind }> | undefined
    >();
    const cancel = (): void => answered.resolve(undefined);
    this.#asks.set(ask.askId, answered.resolve as (answer: FilePathAnswer | undefined) => void);
    signal.addEventListener("abort", cancel, { once: true });
    try {
      this.#parentPort.postMessage(ask);
      return await answered.promise;
    } finally {
      signal.removeEventListener("abort", cancel);
      this.#asks.delete(ask.askId);
    }
  }
}

/** The addon's bytes for one attachment, over the same memory. */
function bufferOf(attachment: Uint8Array): Buffer {
  return Buffer.from(attachment.buffer, attachment.byteOffset, attachment.byteLength);
}
