// Main's side of the client helper: the utility process main forks, connects and closes, the calls
// and streams main makes over its parentPort, the service's ending and the process identity reads
// it asks the helper for, the file-path asks it answers for a window, and the window ports it
// hands over. A fork is made when main connects or asks with no helper running, so a helper that
// exits comes back on the supervisor's next start, at its backoff, or before main's next ask, and
// each window asks for a new port once its old one closes. Every call, stream and ask main holds
// fails once the helper exits. Once disposed at quit nothing is forked again, and a connect or an
// ask is refused. Main loads no addon: the helper reports the client's bounds.

import type {
  DaemonEndingOutcome,
  DaemonEndingRequest,
  InstallerUpdate,
  LoginAgentAction,
} from "@ai-sidekicks/client-sdk";
import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import type { DaemonRepairingDetails } from "@ai-sidekicks/contracts/daemon/recovery";
import type { ServiceStatusFile } from "@ai-sidekicks/contracts/daemon/service-status";
import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import { PREVIEW_EDIT_REFUSED_CODE } from "@ai-sidekicks/contracts/preview/methods";
import { refusal } from "./method-allowlist.js";
import { describeFailure } from "#shared/failure-message.js";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import type { FilePathRefOwner } from "#main/bridge/file-path/refs.js";
import type { PreparedRestore } from "#main/operating-system/contract.js";
import { DiagnosticRateLimit } from "#shared/app-diagnostic/rate-limit.js";
import {
  REQUEST_UNSENDABLE_MESSAGE,
  type DaemonSubscriptionEnd,
} from "#shared/daemon/forwarding.js";
import { NOT_ANSWERING_MESSAGE, type WhileSignedOut } from "#shared/daemon/status-topic.js";

import type { PreviewSaveReadResponse } from "@ai-sidekicks/contracts/preview/page-host";
import { withBytesPlaced } from "#shared/daemon/attachments.js";
import type { ClientHelperAnswer } from "#shared/daemon/port-message.js";

import type {
  AttentionUpdate,
  PageSaveRead,
  PageSaveOffer,
  DesktopHostReply,
  PageHostAsk,
  PageHostAnswer,
  ClientHelperFacts,
  ClientHelperHandshake,
  ClientHelperLinkState,
  ClientHelperServiceAsk,
  LoginAgentState,
  ClientHelperToMainMessage,
  MainToClientHelperMessage,
} from "./messages.js";
import type { MainMethodTypes } from "./method-allowlist.js";

/** Why a connect or an ask made after the quit let the helper go is refused. */
const HELPER_ENDED_MESSAGE = "The client helper has ended for the quit.";

/** A daemon stream main opens, by its wire name. */
export type MainStreamMethod = {
  [Method in keyof MainMethodTypes]: MainMethodTypes[Method] extends { readonly emission: unknown }
    ? Method
    : never;
}[keyof MainMethodTypes];

/** One value the stream `Method` delivers, as its generated table states it. */
export type MainStreamValue<Method extends MainStreamMethod> = (MainMethodTypes[Method] & {
  readonly emission: unknown;
})["emission"];

/**
 * What main's own code reaches the daemon through, each reply and value read as its method's
 * generated type. A call rejects with a {@link DaemonRefusal} for the daemon's or the helper's
 * refusal, and with an `Error` for any other failure, a call the helper did not send among them,
 * whose reason goes to main's log. A stream's end is told once, unless main closed it first.
 */
export interface MainDaemonClient {
  call<Method extends keyof MainMethodTypes>(
    method: Method,
    params: unknown,
  ): Promise<MainMethodTypes[Method]["result"]>;
  subscribe<Method extends MainStreamMethod>(
    method: Method,
    params: unknown,
    onValue: (value: MainStreamValue<Method>) => void,
    onEnded: (end: DaemonSubscriptionEnd) => void,
  ): () => void;
}

/** A refusal in the wire's error shape, as a call main made rejects with it. */
export class DaemonRefusal extends Error {
  public readonly refusal: JsonRpcError;

  public constructor(refusal: JsonRpcError) {
    super(refusal.message);
    this.name = "DaemonRefusal";
    this.refusal = refusal;
  }
}

/** The native client could not load. Restarting the background service cannot repair it. */
export class ClientAddonLoadError extends Error {
  public constructor(isPackaged: boolean) {
    const repair = isPackaged
      ? "Reinstall AI Sidekicks for this computer."
      : "Rebuild the desktop for this operating system and processor.";
    super(`AI Sidekicks could not load its native client. ${repair}`);
    this.name = "ClientAddonLoadError";
  }
}

/** The helper's answer that a service ask threw in the addon, as the ask rejects with it. */
class ServiceAskFailed extends Error {
  public constructor(message: string) {
    super(message);
    this.name = "ServiceAskFailed";
  }
}

/** The helper failed before it could report whether the scheduler started the service. */
export class ScheduledStartUnknown extends Error {
  public constructor(cause: unknown) {
    super(describeFailure(cause), { cause });
    this.name = "ScheduledStartUnknown";
  }
}

/** The part of Electron's `UtilityProcess` main drives the helper through. */
export interface ClientHelperUtilityProcess {
  postMessage(message: MainToClientHelperMessage, transfer?: ClientHelperPortTransfer[]): void;
  on(event: "message", listener: (message: ClientHelperToMainMessage) => void): unknown;
  on(event: "exit", listener: (code: number) => void): unknown;
  kill(): boolean;
}

/** A window's end of its port to the helper: Electron's `MessagePortMain`. */
export interface ClientHelperPortTransfer {
  close(): void;
}

/** A file-path ask the helper sends for one window's call. */
export type FilePathAsk = Extract<
  ClientHelperToMainMessage,
  { readonly kind: "filePaths.swap" | "filePaths.mint" }
>;

/** Main's answer to a file-path ask. */
export type FilePathAnswer = Extract<
  MainToClientHelperMessage,
  { readonly kind: "filePaths.swapped" | "filePaths.swapRefused" | "filePaths.minted" }
>;

/**
 * What the supervisor hears from the helper: the link's state, a starting daemon's answers that it
 * is repairing its database file, and the helper's exit.
 */
export interface ClientHelperListener {
  linkStateChanged(state: ClientHelperLinkState): void;
  repairing(details: DaemonRepairingDetails): void;
  exited(): void;
}

/**
 * A connect's outcome: the daemon's answer to the handshake once the link is up, or the error and,
 * when the failure says, why the service cannot start.
 */
export type ClientHelperConnectOutcome =
  | ClientHelperHandshake
  | Omit<
      Extract<ClientHelperToMainMessage, { readonly kind: "link.connectFailed" }>,
      "kind" | "generation"
    >;

/** What the helper's side in main is built over. */
export interface ClientHelperProcessOptions {
  /** Forks the helper. */
  readonly start: () => ClientHelperUtilityProcess;
  /** Whether a missing native module needs an installer or a local build. */
  readonly isPackaged: boolean;
  /** Whether the helper's handshake presents the token file's token. */
  readonly presentsToken: boolean;
  /** Only the helper can ask the page host, which never sees a renderer request. */
  readonly answerPageRequest: (request: PageHostAsk["request"]) => Promise<DesktopHostReply>;
  /** Answers a file-path ask for `window`; throws for one main cannot answer. */
  readonly answerFilePathAsk: (window: FilePathRefOwner, ask: FilePathAsk) => FilePathAnswer;
  /**
   * Records a window port the helper dropped, a file-path ask main could not answer, a flow update
   * of the helper's own the daemon did not take, writes no pane hears, and why a request was not
   * sent, at most a few times a minute per method.
   */
  readonly logWarning: (message: string) => void;
}

/** One call main holds open. */
interface PendingCall {
  readonly settle: (answer: ClientHelperAnswer | undefined) => void;
}

/** One stream main holds open. */
interface OpenStream {
  readonly deliver: (json: string) => void;
  readonly end: (end: DaemonSubscriptionEnd) => void;
}

/** Main's side of the client helper. */
export class ClientHelperProcess implements MainDaemonClient {
  /** Installed by the desktop poster before opening any window ports. */
  public linkedAttention: ((update: AttentionUpdate) => void) | undefined;
  readonly #options: ClientHelperProcessOptions;
  #helper: ClientHelperUtilityProcess | undefined;
  #listener: ClientHelperListener | undefined;
  #pendingConnect: PromiseWithResolvers<ClientHelperConnectOutcome> | undefined;
  #linkGeneration = 0;
  readonly #calls = new Map<number, PendingCall>();
  readonly #streams = new Map<number, OpenStream>();
  readonly #agents = new Map<number, PromiseWithResolvers<LoginAgentState | null>>();
  readonly #scheduledStarts = new Map<number, PromiseWithResolvers<boolean>>();
  readonly #stopReads = new Map<number, PromiseWithResolvers<string | null>>();
  #lastStop: string | undefined;
  readonly #statusReads = new Map<number, PromiseWithResolvers<ServiceStatusFile | undefined>>();
  readonly #installerReads = new Map<number, PromiseWithResolvers<InstallerUpdate | null>>();
  readonly #signedOutReads = new Map<number, PromiseWithResolvers<WhileSignedOut | undefined>>();
  readonly #completions = new Map<number, PromiseWithResolvers<void>>();
  /** The endings main asked for and the helper has yet to answer, by ask id. */
  readonly #endings = new Map<number, PromiseWithResolvers<DaemonEndingOutcome>>();
  /** The process identity reads main asked for and the helper has yet to answer, by ask id. */
  readonly #identityReads = new Map<number, PromiseWithResolvers<ProcessIdentity | undefined>>();
  /** The current helper's bounds. */
  #facts: ClientHelperFacts | undefined;
  /** Every window that handed main a port, by id, for the file-path asks its calls make. */
  readonly #windows = new Map<number, FilePathRefOwner>();
  /** A window's port held while no helper runs, handed over at the next fork. */
  readonly #heldPorts = new Map<number, ClientHelperPortTransfer>();
  #nextRequestId = 0;
  #nextAskId = 0;
  #isDisposed = false;
  /** How often the log hears why a request was not sent, counted per method. */
  readonly #unsentLogLimit: DiagnosticRateLimit;

  public constructor(options: ClientHelperProcessOptions) {
    this.#options = options;
    this.#unsentLogLimit = new DiagnosticRateLimit(
      (count) => {
        options.logWarning(`The client helper did not send ${String(count)} more requests.`);
      },
      // Unreferenced, so a count still waiting never keeps main from quitting.
      (end, ms) => {
        setTimeout(end, ms).unref();
      },
    );
  }

  /**
   * How long a flush may take before a quit goes ahead without it, in ms. Before the helper first
   * reports, no link has been up and no ending runs, so a quit then has nothing to wait for.
   */
  public get flushWaitMs(): number {
    return this.#facts?.flushWaitMs ?? 0;
  }

  /** Remember stops predating this app launch or explicit Start across helper exits. */
  public async wasStopped(freshStart = false): Promise<boolean> {
    const current = await this.#askService(this.#stopReads, (askId) => ({
      kind: "daemon.readManualStop",
      askId,
      previous: freshStart ? undefined : this.#lastStop,
    }));
    if (current === null) return true;
    if (freshStart || this.#lastStop === undefined) this.#lastStop = current;
    return false;
  }

  /** Observe or change the installed agent against this launch's Stop baseline. */
  public loginAgent(action: LoginAgentAction): Promise<LoginAgentState | null> {
    return this.#askService(this.#agents, (askId) => ({
      kind: "daemon.loginAgent",
      askId,
      action,
      lastStop: this.#lastStop,
    }));
  }

  /** Starts a scheduled account service, returning false when main should start it detached. */
  public async startScheduledService(program: string): Promise<boolean> {
    try {
      return await this.#askService(this.#scheduledStarts, (askId) => ({
        kind: "daemon.startScheduled",
        askId,
        program,
        lastStop: this.#lastStop,
      }));
    } catch (failure) {
      if (failure instanceof ServiceAskFailed || failure instanceof ClientAddonLoadError)
        throw failure;
      throw new ScheduledStartUnknown(failure);
    }
  }

  /** Only the helper that observed the absent listener can hold the service
   * through the exchange. Never tell a replacement helper to release its lock. */
  public async withStoppedService(restore: PreparedRestore): Promise<void> {
    const owner = this.#helper;
    if (!owner || this.#isDisposed) throw new Error(HELPER_ENDED_MESSAGE);
    const hold = (acquire: boolean) =>
      this.#askService(this.#completions, (askId) => ({
        kind: "daemon.setUpdateHold",
        askId,
        acquire,
      }));
    await hold(true);
    try {
      if (this.#helper !== owner || this.#isDisposed) throw new Error(HELPER_ENDED_MESSAGE);
      await restore();
    } finally {
      if (this.#helper === owner && !this.#isDisposed) {
        try {
          await hold(false);
        } catch (error) {
          // If the release failed, the holding process must let go. Preserve
          // the actual result of an exchange already attempted.
          if (this.#helper === owner) owner.kill();
          this.#options.logWarning(describeFailure(error));
        }
      }
    }
  }

  /** Resolve the instance again before each read, including after a failed start or stop. */
  public readServiceStatus(): Promise<ServiceStatusFile | undefined> {
    return this.#askService(this.#statusReads, (askId) => ({
      kind: "daemon.readStatusFile",
      askId,
    }));
  }

  /** Determine the bundled service's update owner before connecting to any running service. */
  public readInstallerUpdate(program: string): Promise<InstallerUpdate | null> {
    return this.#askService(this.#installerReads, (askId) => ({
      kind: "daemon.readInstallerUpdate",
      askId,
      program,
    }));
  }

  /** Reads the scheduler again after a reconnect so a changed registration reaches Runtime. */
  public whileSignedOut(): Promise<WhileSignedOut | undefined> {
    return this.#askService(this.#signedOutReads, (askId) => ({
      kind: "daemon.whileSignedOut",
      askId,
    }));
  }

  /** Removes a banner left in the account's notification history by an earlier process. */
  public withdrawBanner(momentId: string, groupId: string): Promise<void> {
    return this.#askService(this.#completions, (askId) => ({
      kind: "banner.withdraw",
      askId,
      momentId,
      groupId,
    }));
  }

  /**
   * End the service through the client's one ending: the flush, `request`, the drain bound, then
   * the terminate signal and the kill. Resolves once the service has ended, or with the error.
   */
  public async endDaemon(
    request: DaemonEndingRequest,
    purpose?: "restore" | ProcessIdentity,
  ): Promise<DaemonEndingOutcome> {
    const outcome = await this.#askService(this.#endings, (askId) => ({
      kind: "daemon.end",
      askId,
      request,
      ...(typeof purpose === "object" && { selected: purpose }),
      presentsToken: this.#options.presentsToken,
    }));
    // Only adopt the record captured by this ending. Another Stop may have
    // arrived during cleanup or while the reply crossed the helper boundary.
    if (purpose === "restore" && outcome.end !== undefined && outcome.manualStop !== undefined) {
      this.#lastStop = outcome.manualStop;
    }
    return outcome;
  }

  /** Wait until the erasing service has released its data folder. Never signal it. */
  public async waitForDaemonErase(identity: ProcessIdentity): Promise<void> {
    const outcome = await this.#askService(this.#endings, (askId) => ({
      kind: "daemon.waitForErase",
      askId,
      identity,
    }));
    if (outcome.error !== undefined) throw new Error((outcome.error as JsonRpcError).message);
  }

  /**
   * End the named process. Allow an idle restart the full drain before signaling.
   */
  public endDaemonProcess(
    identity: ProcessIdentity,
    reason: "unresponsive" | "idleRestart",
  ): Promise<DaemonEndingOutcome> {
    return this.#askService(this.#endings, (askId) => ({
      kind: "daemon.endProcess",
      afterIdleRestart: reason === "idleRestart",
      askId,
      identity,
    }));
  }

  /**
   * The identity of the process `processId` names now, or `undefined` when no process holds it.
   * Rejects with the system's error.
   */
  public readProcessIdentity(processId: number): Promise<ProcessIdentity | undefined> {
    return this.#askService(this.#identityReads, (askId) => ({
      kind: "process.identityRead",
      askId,
      processId,
    }));
  }

  /** Hear the link's state and the helper's exit; one listener, the supervisor. */
  public listen(listener: ClientHelperListener): void {
    this.#listener = listener;
  }

  /**
   * Connect the helper, forking it first when none runs; `waitsForStart` waits for a daemon that is
   * starting, within the client's handshake deadline, rather than trying once. Resolves with the
   * daemon's handshake answer once the link is up, or with the wire's error the connect failed
   * with; rejects when the helper exits first, or once disposed.
   */
  public connect(waitsForStart: boolean): Promise<ClientHelperConnectOutcome> {
    const helper = this.#runningHelper();
    if (helper === undefined) {
      return Promise.reject(new Error(HELPER_ENDED_MESSAGE));
    }
    if (this.#pendingConnect !== undefined) return this.#pendingConnect.promise;
    this.#pendingConnect = Promise.withResolvers<ClientHelperConnectOutcome>();
    helper.postMessage({
      kind: "link.connect",
      generation: ++this.#linkGeneration,
      presentsToken: this.#options.presentsToken,
      waitsForStart,
      ...(this.#lastStop === undefined ? {} : { lastStop: this.#lastStop }),
    });
    return this.#pendingConnect.promise;
  }

  /**
   * Close the link the helper holds: its calls and streams end, a connect under way is dropped
   * unsettled, and the helper keeps running.
   */
  public closeLink(): void {
    this.#linkGeneration += 1;
    this.#pendingConnect = undefined;
    this.#helper?.postMessage({ kind: "link.close" });
  }

  /** End the helper for good, at quit: nothing is forked again. */
  public dispose(): void {
    this.#isDisposed = true;
    for (const port of this.#heldPorts.values()) {
      port.close();
    }
    this.#heldPorts.clear();
    this.#helper?.kill();
  }

  /**
   * Hand `window`'s port to the helper, or hold it until the next fork. A window that asks again
   * replaces the port it held. A selected computer always requires a live service.
   */
  public adoptWindowPort(
    window: FilePathRefOwner,
    port: ClientHelperPortTransfer,
    selection?: MachineConnectionSubscribeRequest,
  ): void {
    if (this.#isDisposed || window.isDestroyed()) {
      port.close();
      return;
    }
    if (!this.#windows.has(window.id)) {
      this.#windows.set(window.id, window);
      window.once("destroyed", () => {
        this.#windows.delete(window.id);
        this.#heldPorts.get(window.id)?.close();
        this.#heldPorts.delete(window.id);
      });
    }
    if (this.#helper === undefined) {
      if (selection) {
        port.close();
        return;
      }
      this.#heldPorts.get(window.id)?.close();
      this.#heldPorts.set(window.id, port);
      return;
    }
    this.#helper.postMessage(
      {
        kind: "window.port",
        windowId: window.id,
        ...(selection === undefined ? {} : { selection }),
      },
      [port],
    );
  }

  public call<Method extends keyof MainMethodTypes>(
    method: Method,
    params: unknown,
    signal?: AbortSignal,
  ): Promise<MainMethodTypes[Method]["result"]> {
    return this.#request(
      (callId) => ({ kind: "call", callId, method, params, attachments: [] }),
      signal,
    ) as Promise<MainMethodTypes[Method]["result"]>;
  }

  /** Parent-only read. A document may request a save but can never receive a part. */
  public readPageSave(
    read: PageSaveRead,
    signal: AbortSignal,
  ): Promise<PageSaveOffer | PreviewSaveReadResponse> {
    return this.#request((callId) => ({ kind: "page.save", callId, read }), signal) as Promise<
      PageSaveOffer | PreviewSaveReadResponse
    >;
  }

  #request(
    message: (callId: number) => MainToClientHelperMessage,
    signal?: AbortSignal,
  ): Promise<unknown> {
    const helper = this.#helper;
    if (helper === undefined) {
      return Promise.reject(new Error(NOT_ANSWERING_MESSAGE));
    }
    const callId = this.#nextRequestId++;
    const answered = Promise.withResolvers<ClientHelperAnswer | undefined>();
    const cancel = (): void => {
      if (this.#calls.delete(callId)) {
        helper.postMessage({ kind: "call.cancel", callId });
        answered.resolve(undefined);
      }
    };
    signal?.throwIfAborted();
    signal?.addEventListener("abort", cancel, { once: true });
    this.#calls.set(callId, { settle: answered.resolve });
    helper.postMessage(message(callId));
    return answered.promise.then((answer) => {
      signal?.removeEventListener("abort", cancel);
      return valueOf(answer);
    });
  }

  public subscribe<Method extends MainStreamMethod>(
    method: Method,
    params: unknown,
    onValue: (value: MainStreamValue<Method>) => void,
    onEnded: (end: DaemonSubscriptionEnd) => void,
    restartIdentity?: ProcessIdentity,
  ): () => void {
    const helper = this.#helper;
    if (helper === undefined) {
      onEnded({ reason: "failed", message: NOT_ANSWERING_MESSAGE });
      return () => undefined;
    }
    const streamId = this.#nextRequestId++;
    this.#streams.set(streamId, {
      deliver: (json) => {
        onValue(JSON.parse(json) as MainStreamValue<Method>);
      },
      end: onEnded,
    });
    helper.postMessage({
      kind: "stream.open",
      streamId,
      method,
      params,
      attachments: [],
      ...(restartIdentity && { restartIdentity }),
    });
    return () => {
      if (this.#streams.delete(streamId)) {
        this.#helper?.postMessage({ kind: "stream.close", streamId });
      }
    };
  }

  /**
   * Sends the helper the ask `askOf` builds, forking it first when none runs, and holds it in
   * `pending` until the helper answers or exits; refused once disposed.
   */
  #askService<Answer>(
    pending: Map<number, PromiseWithResolvers<Answer>>,
    askOf: (askId: number) => ClientHelperServiceAsk,
  ): Promise<Answer> {
    const helper = this.#runningHelper();
    if (helper === undefined) {
      return Promise.reject(new Error(HELPER_ENDED_MESSAGE));
    }
    const askId = this.#nextAskId++;
    const answered = Promise.withResolvers<Answer>();
    pending.set(askId, answered);
    helper.postMessage(askOf(askId));
    return answered.promise;
  }

  /** The helper running now, forked when none is; `undefined` once disposed, forking nothing. */
  #runningHelper(): ClientHelperUtilityProcess | undefined {
    if (this.#isDisposed) return undefined;
    if (this.#helper !== undefined) return this.#helper;
    const helper = this.#options.start();
    this.#helper = helper;
    helper.on("message", (message) => {
      if (this.#helper === helper) this.#receive(helper, message);
    });
    helper.on("exit", () => {
      this.#exited(helper);
    });
    for (const [windowId, port] of this.#heldPorts) {
      helper.postMessage({ kind: "window.port", windowId }, [port]);
    }
    this.#heldPorts.clear();
    return helper;
  }

  async #answerPage(
    helper: ClientHelperUtilityProcess,
    { askId, request }: PageHostAsk,
  ): Promise<void> {
    let answer: PageHostAnswer;
    try {
      answer = {
        kind: "page.answered",
        askId,
        json: JSON.stringify(await this.#options.answerPageRequest(request)),
      };
    } catch (error: unknown) {
      answer = {
        kind: "page.answered",
        askId,
        error:
          request.method === "preview.page.edit"
            ? refusal(
                JsonRpcErrorCode.DomainRefusal,
                PREVIEW_EDIT_REFUSED_CODE,
                describeFailure(error),
              )
            : { code: JsonRpcErrorCode.InternalError, message: describeFailure(error) },
      };
    }
    if (helper === this.#helper) helper.postMessage(answer);
  }

  #receive(helper: ClientHelperUtilityProcess, message: ClientHelperToMainMessage): void {
    // A message already in the port can outlive the attempt main closed.
    if ("generation" in message && message.generation !== this.#linkGeneration) return;
    switch (message.kind) {
      case "linked.attention":
        this.linkedAttention?.(message.update);
        return;
      case "page.requested":
        void this.#answerPage(helper, message);
        return;
      case "call.served":
      case "call.refused":
      case "call.unsendable":
      case "call.failed": {
        const pending = this.#calls.get(message.callId);
        this.#calls.delete(message.callId);
        pending?.settle(message);
        return;
      }
      case "stream.opened":
        return;
      case "stream.value":
        this.#streams.get(message.streamId)?.deliver(message.json);
        return;
      case "stream.ended": {
        const stream = this.#streams.get(message.streamId);
        this.#streams.delete(message.streamId);
        stream?.end(message.end);
        return;
      }
      case "link.connected":
        this.#settleConnect(message.handshake);
        return;
      case "link.connectFailed":
        this.#settleConnect(message);
        return;
      case "helper.loadFailed":
        this.#options.logWarning(`Could not load the native client. ${message.detail}`);
        this.#exited(helper, new ClientAddonLoadError(this.#options.isPackaged));
        helper.kill();
        return;
      case "helper.started": {
        this.#facts = message;
        return;
      }
      case "daemon.agentState":
        takeAsk(this.#agents, message.askId)?.resolve(message.status);
        return;
      case "daemon.scheduled":
        takeAsk(this.#scheduledStarts, message.askId)?.resolve(message.didStart);
        return;
      case "daemon.manualStop":
        takeAsk(this.#stopReads, message.askId)?.resolve(message.lastStop);
        return;
      case "daemon.statusFile":
        takeAsk(this.#statusReads, message.askId)?.resolve(message.status);
        return;
      case "daemon.installerUpdate":
        takeAsk(this.#installerReads, message.askId)?.resolve(message.installer);
        return;
      case "daemon.signedOutStatus":
        takeAsk(this.#signedOutReads, message.askId)?.resolve(message.status);
        return;
      case "banner.withdrawn":
      case "daemon.updateHoldSet":
        takeAsk(this.#completions, message.askId)?.resolve();
        return;
      case "daemon.ended":
        takeAsk(this.#endings, message.askId)?.resolve(message.outcome);
        return;
      case "process.identity":
        takeAsk(this.#identityReads, message.askId)?.resolve(message.identity);
        return;
      case "process.identityRefused":
        takeAsk(this.#identityReads, message.askId)?.reject(new Error(message.error));
        return;
      case "service.askFailed":
        (
          takeAsk(this.#agents, message.askId) ??
          takeAsk(this.#scheduledStarts, message.askId) ??
          takeAsk(this.#stopReads, message.askId) ??
          takeAsk(this.#statusReads, message.askId) ??
          takeAsk(this.#installerReads, message.askId) ??
          takeAsk(this.#signedOutReads, message.askId) ??
          takeAsk(this.#completions, message.askId) ??
          takeAsk(this.#endings, message.askId) ??
          takeAsk(this.#identityReads, message.askId)
        )?.reject(new ServiceAskFailed(message.error));
        return;
      case "link.state":
        this.#listener?.linkStateChanged(message.state);
        return;
      case "link.repairing":
        this.#listener?.repairing(message.details);
        return;
      case "filePaths.swap":
      case "filePaths.mint":
        helper.postMessage(this.#answerFilePathAsk(message));
        return;
      case "window.portDropped":
        this.#options.logWarning(
          `The client helper dropped window ${String(message.windowId)}'s port: ${message.reason}`,
        );
        return;
      case "flowControl.failed":
        this.#options.logWarning(
          `The client helper's flow update for a shell was not taken: ${message.message}`,
        );
        return;
      case "shellWrite.failed":
        this.#options.logWarning(`The client helper's writes to a shell: ${message.message}`);
        return;
      case "request.unsendableReason":
        if (this.#unsentLogLimit.admit(message.method)) {
          this.#options.logWarning(`The client helper did not send a request: ${message.message}`);
        }
        return;
    }
  }

  /**
   * Main's answer to one file-path ask. A window that has gone, or an answer main could not make,
   * refuses a swap and mints nothing, so the helper's call settles rather than waiting.
   */
  #answerFilePathAsk(ask: FilePathAsk): FilePathAnswer {
    const window = this.#windows.get(ask.windowId);
    try {
      if (window === undefined || window.isDestroyed()) {
        throw new Error("The window that made the call has closed.");
      }
      return this.#options.answerFilePathAsk(window, ask);
    } catch (failure) {
      const message = failure instanceof Error ? failure.message : String(failure);
      this.#options.logWarning(`A file-path ask for ${ask.method} was not answered: ${message}`);
      return ask.kind === "filePaths.swap"
        ? { kind: "filePaths.swapRefused", askId: ask.askId, issues: [{ path: [], message }] }
        : { kind: "filePaths.minted", askId: ask.askId, fileRefs: {} };
    }
  }

  #settleConnect(outcome: ClientHelperConnectOutcome): void {
    const pending = this.#pendingConnect;
    this.#pendingConnect = undefined;
    pending?.resolve(outcome);
  }

  /** The helper exited: everything main held on it fails once, and the supervisor is told. */
  #exited(helper: ClientHelperUtilityProcess, failure?: ClientAddonLoadError): void {
    if (this.#helper !== helper) {
      return;
    }
    this.#helper = undefined;
    this.linkedAttention?.({ kind: "devices", machines: [] });
    this.#facts = undefined;
    const pendingConnect = this.#pendingConnect;
    this.#pendingConnect = undefined;
    pendingConnect?.reject(failure ?? new Error("The client helper exited before it connected."));
    const asks = [
      ...this.#agents.values(),
      ...this.#scheduledStarts.values(),
      ...this.#stopReads.values(),
      ...this.#statusReads.values(),
      ...this.#installerReads.values(),
      ...this.#signedOutReads.values(),
      ...this.#completions.values(),
      ...this.#endings.values(),
      ...this.#identityReads.values(),
    ];
    this.#agents.clear();
    this.#scheduledStarts.clear();
    this.#stopReads.clear();
    this.#statusReads.clear();
    this.#installerReads.clear();
    this.#signedOutReads.clear();
    this.#completions.clear();
    this.#endings.clear();
    this.#identityReads.clear();
    for (const ask of asks) {
      ask.reject(failure ?? new Error("The client helper exited before it answered."));
    }
    const calls = [...this.#calls.values()];
    this.#calls.clear();
    for (const call of calls) {
      call.settle(undefined);
    }
    const streams = [...this.#streams.values()];
    this.#streams.clear();
    for (const stream of streams) {
      stream.end({ reason: "failed", message: NOT_ANSWERING_MESSAGE });
    }
    if (!this.#isDisposed) {
      this.#listener?.exited();
    }
  }
}

/** Takes the ask `askId` out of `pending`, which holds it until the helper answers. */
function takeAsk<Answer>(
  pending: Map<number, PromiseWithResolvers<Answer>>,
  askId: number,
): PromiseWithResolvers<Answer> | undefined {
  const ask = pending.get(askId);
  pending.delete(askId);
  return ask;
}

/** A call's value from its answer; `undefined` is a helper that exited before it answered. */
function valueOf(answer: ClientHelperAnswer | undefined): unknown {
  if (answer === undefined) {
    throw new Error(NOT_ANSWERING_MESSAGE);
  }
  switch (answer.kind) {
    case "call.refused":
      throw new DaemonRefusal(answer.refusal);
    case "call.served":
      return withBytesPlaced(JSON.parse(answer.json), answer.attachments);
    case "call.unsendable":
      throw new Error(REQUEST_UNSENDABLE_MESSAGE);
    default:
      throw new Error(answer.kind === "call.failed" ? answer.message : NOT_ANSWERING_MESSAGE);
  }
}
