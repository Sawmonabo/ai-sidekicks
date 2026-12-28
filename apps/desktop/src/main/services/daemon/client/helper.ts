// Main owns the service lifecycle. Extra destinations use this authenticated local connection.
import type { PresenceHeartbeatSendRequest } from "@ai-sidekicks/contracts/presence";
import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import { describeFailure } from "#shared/failure-message.js";
import type { ClientHelperWindowAnswer } from "#shared/daemon/port-message.js";
import {
  desktopHandshake,
  type ClientHelperAddon,
  type ClientHelperConnectAnswer,
} from "./addon.js";
import { Channel } from "./channel.js";
import { ClientConnection } from "./connection.js";
import { LinkedAttention } from "./linked-attention.js";
import { Targets } from "./targets.js";
import type {
  ClientHelperHandshake,
  ClientHelperLinkState,
  ClientHelperToMainMessage,
  MainToClientHelperMessage,
} from "./messages.js";
import { PageRequests } from "./page-requests.js";
import { answerServiceAsk } from "./service-asks.js";
import { wireErrorOf } from "./wire-error.js";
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

/** Local connection and remote channels derived from this exact client. */
class ClientHelper {
  readonly #local: ClientConnection;
  readonly #targets: Targets;
  readonly #parentPort: ClientHelperParentPort;
  readonly #addon: ClientHelperAddon;
  readonly #mainChannel: Channel;
  #linkGeneration: number | undefined;
  readonly #pageRequests = new PageRequests((request) => {
    this.#parentPort.postMessage(request);
  });
  public constructor(parentPort: ClientHelperParentPort, addon: ClientHelperAddon) {
    this.#parentPort = parentPort;
    const attention = new LinkedAttention((update) => {
      const generation = this.#linkGeneration;
      if (generation !== undefined)
        parentPort.postMessage({ kind: "linked.attention", generation, update });
    });
    this.#targets = new Targets(attention);
    this.#local = new ClientConnection(parentPort, attention.local.bind(attention));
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
      case "page.save": {
        const target = this.#targets.selected(message.read.source.selection);
        if (target) target.readPageSave(this.#mainChannel, message);
        else
          this.#mainChannel.post({
            kind: "call.failed",
            callId: message.callId,
            message: "The page is no longer connected.",
          });
        return;
      }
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
          if (message.selection === undefined) this.#local.serveWindow(message.windowId, port);
          else this.#targets.serve(this.#parentPort, message.selection, message.windowId, port);
        }
        return;
      case "daemon.readStatusFile":
      case "daemon.readInstallerUpdate":
      case "daemon.readManualStop":
      case "daemon.startScheduled":
      case "daemon.setUpdateHold":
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
        this.#local.answer(message);
        return;
      }
      default:
        if (message.kind === "call" && message.method === "presence.heartbeat.send")
          this.#targets.presence(message.params as PresenceHeartbeatSendRequest);
        this.#local.receive(this.#mainChannel, message);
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
    this.#local.opening();
    const isCurrent = (): boolean => generation === this.#linkGeneration;
    let isReconnecting = false;
    const onState = (state: ClientHelperLinkState): void => {
      if (!isCurrent()) return;
      if (state !== "quiet" && state !== "open") {
        // A fast reopen can overtake the loss. Forget each old socket once, so an update
        // queued while reconnecting is not sent twice.
        if (!isReconnecting) {
          this.#pageRequests.close();
          this.#local.interrupted();
          this.#targets.disconnect();
        }
        isReconnecting = typeof state === "string";
        if (typeof state === "object" && !state.reopened.restartOnly && this.#local.current) {
          this.#local.resume();
          this.#targets.connect(this.#local.current);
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
      this.#local.failed(error);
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
      this.#local.failed(error);
      return;
    }
    const { initializeResponse } = handshake;
    this.#parentPort.postMessage({ kind: "link.connected", generation, handshake });
    this.#local.connected(connected.client, initializeResponse);
    if (!connected.restartOnly) {
      this.#local.resume();
      this.#targets.connect(connected.client);
    }
  }

  /**
   * Closes the link: a client held ends with every call and stream on it, a connect under way is
   * dropped, and later requests fail until the next connect.
   */
  async #closeLink(): Promise<void> {
    this.#pageRequests.close();
    const client = this.#local.current;
    this.#targets.disconnect();
    this.#linkGeneration = undefined;
    this.#addon.instance.cancelLink();
    this.#local.close();
    await client?.close();
  }
}
