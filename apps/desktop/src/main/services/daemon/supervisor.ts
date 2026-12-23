// The client owns handshakes, socket retries and shutdown. Main decides when to start or
// replace a service. A normal quit leaves the service, its runs and its shells running.

import type {
  DaemonDataEraseResponse,
  DaemonDataStoreUnavailableDetails,
} from "@ai-sidekicks/contracts/daemon/data";
import type { DaemonEnded, DaemonEndingOutcome } from "@ai-sidekicks/client-sdk";
import type {
  BackupId,
  DaemonBackupRestoredPayload,
  OfflineBackupListing,
} from "@ai-sidekicks/contracts/daemon/backup";
import {
  DAEMON_REPAIRING_CODE,
  type DaemonRepairingDetails,
} from "@ai-sidekicks/contracts/daemon/recovery";
import type {
  DaemonCannotStart,
  ServiceStatusFile,
} from "@ai-sidekicks/contracts/daemon/service-status";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ConnectionInitializeResponse } from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import { SERVICE_START_BACKOFF_MS } from "#shared/daemon/restart-backoff.js";
import type {
  DaemonConnection,
  MainProcessState,
  ServiceCannotStop,
} from "#shared/daemon/status-topic.js";
import type { MainDiagnosticLog } from "../diagnostic-log.js";
import { describeFailure } from "#shared/failure-message.js";
import {
  ClientAddonLoadError,
  DaemonRefusal,
  ServiceAskFailed,
  type ClientHelperConnectOutcome,
  type ClientHelperListener,
  type ClientHelperProcess,
} from "./client/process.js";
import type { ClientHelperLinkState } from "./client/messages.js";
import {
  isLinkedProcessRunning,
  isNoService,
  negotiationOf,
  readLinkedIdentity,
  repairProgressOf,
  waitForStartedService,
} from "./link/handshake.js";
import { NOT_CONNECTED_MESSAGE, unlinkedState, type DaemonLink } from "./link/status.js";
import type { OfflineBackups } from "./service/backups.js";
import { describeExit, type StartedService } from "./service/start.js";

const LOG_SOURCE = "main/services/daemon";

/** What the supervisor reaches the service through, and where it records what went wrong. */
export interface DaemonSupervisorOptions {
  readonly backups: OfflineBackups;
  /** Where the supervisor publishes the service's state and the connected client. */
  readonly link: DaemonLink;
  /** The one client connection, process identity reads and shutdown. */
  readonly helper: Pick<
    ClientHelperProcess,
    | "connect"
    | "closeLink"
    | "dispose"
    | "listen"
    | "call"
    | "subscribe"
    | "facts"
    | "readServiceStatus"
    | "whileSignedOut"
    | "endDaemon"
    | "endDaemonProcess"
    | "waitForDaemonErase"
    | "readProcessIdentity"
  >;
  /** Recheck before spawning after a scheduler lookup. External management omits this operation. */
  readonly startService:
    | ((canStart: () => boolean) => Promise<StartedService | undefined>)
    | undefined;
  /** Verify the preceding erase has been acknowledged before sending another. */
  readonly prepareErase: () => Promise<void>;
  /** Reopen for profile cleanup only once the erasing service has exited. */
  readonly finishErase: (
    result: DaemonDataEraseResponse | undefined,
    serviceExit: Promise<void>,
  ) => Promise<void>;
  readonly log: Pick<MainDiagnosticLog, "write">;
}

/** The person's two requests that end the service's work. */
export type ServiceEndingMethod = "daemon.stop" | "daemon.restart";

/** Where the supervisor is: running a start, waiting to start again, linked, or done trying. */
type SupervisorPhase =
  | "idle"
  | "starting"
  | "waiting"
  | "linked"
  | "degraded"
  | "stopped"
  | "quitting"
  | "disposed";

/** One link and the service process it reaches, when known. */
interface CurrentLink {
  readonly identity: ProcessIdentity | undefined;
  readonly isReconnecting?: true;
}

/** Main's supervisor of the background service. */
export class DaemonSupervisor implements ClientHelperListener {
  readonly #link: DaemonLink;
  readonly #helper: DaemonSupervisorOptions["helper"];
  readonly #options: DaemonSupervisorOptions;
  readonly #log: Pick<MainDiagnosticLog, "write">;
  #phase: SupervisorPhase = "idle";
  #current: CurrentLink | undefined;
  #reopenedDuringStart: ConnectionInitializeResponse | undefined;
  #isRestoring = false;
  /** The service this app started last, while it has not been seen to exit. */
  #startedService: StartedService | undefined;
  /** An ending under way; the next start waits it out, so the service can take the data folder. */
  #ending: Promise<void> | undefined;
  #consecutiveFailedStarts = 0;
  /** Waits taken since the last link, loss or `Retry`; each start after one takes the next. */
  #startWaitsInARow = 0;
  /** Whether a link has been lost since the service last answered, so starts read as a return. */
  #isBringingBack = false;
  #isStopRequested = false;
  #isErasing = false;
  #whileSignedOut: MainProcessState["whileSignedOut"];
  /** Why the service cannot start, as its status file or the last connect's failure said. */
  #cannotStart: MainProcessState["cannotStart"];
  /** Why the service cannot start, as the last failed connect of a start said. */
  #connectCannotStart: DaemonCannotStart | undefined;
  /** Why the person's last `Stop` did not happen. */
  #cannotStop: ServiceCannotStop | undefined;
  #retryTimer: ReturnType<typeof setTimeout> | undefined;
  readonly #logWarning = (message: string): void => {
    this.#log.write({ level: "warning", source: LOG_SOURCE, message });
  };

  public constructor(options: DaemonSupervisorOptions) {
    this.#options = options;
    this.#link = options.link;
    this.#helper = options.helper;
    options.helper.listen(this);
    this.#log = options.log;
  }

  /** Look for the service, starting it when allowed and none answers. Called once at startup. */
  public start(): void {
    if (this.#phase !== "idle") {
      return;
    }
    void this.#attemptStart();
  }

  /** Read the configured backups even when the service cannot open its store. */
  public async readBackups(folder?: string): Promise<OfflineBackupListing> {
    if (folder === undefined && this.#current !== undefined) {
      const { folder: configured, backups } = await this.#helper.call("daemon.backup.read", {});
      return { folder: configured, backups };
    }
    return this.#options.backups.list(folder);
  }

  /** Restore a listed backup. Restart after replacement or a failed restore of a live store. */
  public async requestRestore(
    backupId: BackupId,
    offlineFolder?: string | null,
  ): Promise<DaemonBackupRestoredPayload> {
    if (this.#isRestoring || this.#isErasing || this.#ending !== undefined) {
      throw new Error("The background service is already stopping or replacing its data.");
    }
    if (this.#phase !== "linked" && this.#phase !== "degraded" && this.#phase !== "stopped") {
      throw new Error("Wait for the background service to finish starting, then try again.");
    }
    const current = this.#current;
    if (offlineFolder !== undefined && current !== undefined) {
      throw new Error("The background service is running again. Choose a backup in Runtime.");
    }
    this.#isRestoring = true;
    let shouldRestart = false;
    try {
      const listing = await this.readBackups(offlineFolder ?? undefined);
      if (listing.backups.filter((entry) => entry.backupId === backupId).length !== 1) {
        throw new Error("Choose a backup that appears once in the folder.");
      }
      if (this.#isLettingGo() || current !== this.#current) {
        throw new Error("The background service changed while reading the backup. Try again.");
      }
      if (current !== undefined) {
        await this.#endService("daemon.stop");
        shouldRestart = true;
      }
      if (this.#isLettingGo()) {
        throw new Error("The app is quitting.");
      }
      const restored = await this.#options.backups.restore(listing.folder, backupId);
      shouldRestart = true;
      return restored;
    } finally {
      this.#isRestoring = false;
      if (shouldRestart || (current !== undefined && this.#current === undefined))
        this.requestStart();
    }
  }

  /** Retry immediately with a full set of attempts when no start or link is active. */
  public requestStart(): void {
    if (this.#isErasing || this.#isRestoring) return;
    if (this.#phase === "starting" || this.#phase === "linked" || this.#isLettingGo()) {
      return;
    }
    this.#clearRetry();
    this.#consecutiveFailedStarts = 0;
    this.#startWaitsInARow = 0;
    this.#isStopRequested = false;
    this.#cannotStop = undefined;
    // A fresh start reads as one, not as the return of a link lost before it.
    this.#isBringingBack = false;
    void this.#attemptStart();
  }

  /** Keep the client through socket retries and replace a service that exits or stops answering. */
  public linkStateChanged(state: ClientHelperLinkState): void {
    if (typeof state === "object") {
      if (this.#phase === "starting") this.#reopenedDuringStart = state.reopened;
      if (this.#phase === "linked") void this.#reconnected(state.reopened);
      return;
    }
    if (this.#phase !== "linked") return;
    if (state === "reconnecting") {
      this.#reconnecting();
      return;
    }
    if (state === "deviceChanged") {
      this.#helper.closeLink();
      this.#linkLost("the service's device changed");
      return;
    }
    if (state !== "silent" && state !== "down") return;
    const identity = this.#current?.identity;
    this.#helper.closeLink();
    if (
      !this.#isErasing &&
      this.#options.startService !== undefined &&
      identity !== undefined &&
      this.#ending === undefined
    ) {
      this.#endProcess(identity);
    }
    this.#linkLost(`the link reported ${state}`);
  }

  /** A starting service answered that it is repairing its database file. */
  public repairing(details: DaemonRepairingDetails): void {
    if (!this.#isBringingBack && this.#phase === "starting") {
      this.#reportUnlinked({ kind: "repairing", progress: details.progress });
    }
  }

  /** The helper exited: a link it held is lost, and the next start forks it again. */
  public exited(): void {
    if (this.#phase === "linked") {
      this.#linkLost("the client helper exited");
    }
  }

  /** Stop or restart the service. Reject with a DaemonRefusal if the ending fails. */
  public async endService(method: ServiceEndingMethod): Promise<DaemonEnded> {
    if (this.#isErasing || this.#isRestoring) {
      throw new Error("The service is already replacing its data.");
    }
    return this.#endService(method);
  }

  /** Wait for the erase's own shutdown. Killing a disconnected service could interrupt deletion. */
  public async requestErase(): Promise<DaemonDataEraseResponse> {
    const identity = this.#connectedIdentity();
    if (identity === undefined) throw new Error(NOT_CONNECTED_MESSAGE);
    if (this.#isErasing || this.#isRestoring || this.#ending !== undefined) {
      throw new Error("The service is already stopping or replacing its data.");
    }
    this.#isErasing = true;
    try {
      await this.#options.prepareErase();
      if (this.#connectedIdentity() !== identity) {
        throw new Error("The background service changed before the erase. Try again.");
      }
    } catch (failure) {
      this.#isErasing = false;
      if (this.#current === undefined) this.requestStart();
      throw failure;
    }
    const request = Promise.resolve().then(() => this.#helper.call("daemon.data.erase", {}));
    this.#trackEnding(
      request
        .then(
          (result) => this.#options.finishErase(result, this.#helper.waitForDaemonErase(identity)),
          (failure: unknown) => {
            if (failure instanceof DaemonRefusal && !mayHaveLostReply(failure.refusal)) {
              this.#isErasing = false;
              if (this.#current === undefined) this.requestStart();
              return;
            }
            // A lost reply can race the erase. Never signal or replace the service in this case.
            return this.#options.finishErase(undefined, this.#helper.waitForDaemonErase(identity));
          },
        )
        .finally(() => {
          this.#isErasing = false;
        }),
    );
    try {
      return await request;
    } catch (failure) {
      if (
        failure instanceof DaemonRefusal &&
        failure.refusal.data?.type === "daemon.data.storeUnavailable"
      ) {
        const fields = failure.refusal.data.fields as unknown as DaemonDataStoreUnavailableDetails;
        throw new Error(
          fields.cause === "locked"
            ? "Unlock the keychain, then try again."
            : "The keychain cannot be used right now. Nothing was erased.",
          { cause: failure },
        );
      }
      throw failure;
    }
  }

  /**
   * The quit: send `daemon.flush` alone and wait for its answer, and for an ending still under
   * way, then let the service go as `dispose` does. A refusal is an answer; with no link up there
   * is nothing to flush. The quit's own wait bounds both. Nothing starts once the quit begins, so
   * a `Restart` the quit interrupts leaves no new service.
   */
  public async flushAtQuit(): Promise<void> {
    this.#phase = "quitting";
    this.#clearRetry();
    try {
      if (this.#current !== undefined && !this.#isErasing) {
        await flushService(this.#helper);
      }
    } finally {
      // The ending's signals are due while main runs, whatever the flush did; a quit before them
      // would leave a hung service running.
      await this.#ending;
      await this.dispose();
    }
  }

  /**
   * Let the service go at quit: stop every timer, cancel a pending start and end the client
   * helper, which closes main's connection. The service is never signaled, and nothing starts
   * afterward.
   */
  public dispose(): Promise<void> {
    this.#phase = "disposed";
    this.#clearRetry();
    this.#current = undefined;
    this.#helper.dispose();
    return Promise.resolve();
  }

  async #endService(method: ServiceEndingMethod): Promise<DaemonEnded> {
    if (this.#current === undefined || this.#isLettingGo()) {
      throw new Error(NOT_CONNECTED_MESSAGE);
    }
    const isStop = method === "daemon.stop";
    // Set before anything is sent, so a loss landing before the ending settles reads as the stop.
    this.#isStopRequested = isStop;
    this.#cannotStop = undefined;
    const ending = this.#helper.endDaemon(isStop ? "stop" : "restart");
    this.#trackEnding(ending.then(() => undefined));
    let outcome: DaemonEndingOutcome;
    try {
      outcome = await ending;
    } catch (failure) {
      // The helper answered that no ending ran, so a later loss is not the person's stop. An ending
      // its exit cut short may have stopped the service, and the loss that follows still reads so.
      if (failure instanceof ServiceAskFailed) {
        this.#isStopRequested = false;
      }
      throw failure;
    }
    // The client's own socket would otherwise keep retrying the service we just ended.
    if (outcome.end !== undefined && this.#phase === "linked") {
      this.#helper.closeLink();
      this.#linkLost();
    }
    if (isStop) {
      await this.#readCannotStop(outcome.error as JsonRpcError | undefined);
    }
    if (outcome.end === undefined) {
      // The ending failed: the service may still run, and its link with it.
      this.#isStopRequested = false;
      throw new DaemonRefusal(outcome.error as JsonRpcError);
    }
    return outcome.end;
  }

  async #readWhileSignedOut(): Promise<void> {
    try {
      this.#whileSignedOut = await this.#helper.whileSignedOut();
    } catch (failure) {
      this.#whileSignedOut = undefined;
      this.#logWarning(`Could not read the signed-out setting. ${describeFailure(failure)}`);
    }
  }

  async #attemptStart(): Promise<void> {
    this.#phase = "starting";
    this.#reopenedDuringStart = undefined;
    if (!this.#isBringingBack) {
      this.#reportUnlinked({ kind: "connecting" });
    }
    // A service being ended still holds the data folder, so a new one would refuse to start.
    await this.#ending;
    if (this.#isLettingGo()) {
      return;
    }
    let initializeResponse: ConnectionInitializeResponse;
    try {
      initializeResponse = await this.#connectOrStart();
    } catch (failure) {
      // Both reads need the native client too. A broken installation needs one clear error.
      if (!(failure instanceof ClientAddonLoadError)) {
        const [cannotStart] = await Promise.all([
          this.#readCannotStart(),
          this.#readWhileSignedOut(),
        ]);
        this.#cannotStart = cannotStart;
      }
      this.#startFailed(failure);
      return;
    }
    await this.#readWhileSignedOut();
    let identity: ProcessIdentity | undefined;
    try {
      identity = await readLinkedIdentity(
        this.#helper,
        this.#logWarning,
        this.#liveStartedService(),
        () => {
          this.#endStartedService();
        },
      );
    } catch (readFailure) {
      this.#helper.closeLink();
      this.#startFailed(readFailure);
      return;
    }
    if (this.#isLettingGo()) {
      this.#helper.closeLink();
      return;
    }
    this.#phase = "linked";
    this.#isBringingBack = false;
    this.#cannotStop = undefined;
    this.#publishLink(this.#reopenedDuringStart ?? initializeResponse, identity);
    this.#reopenedDuringStart = undefined;
  }

  #publishLink(
    initializeResponse: ConnectionInitializeResponse,
    identity: ProcessIdentity | undefined,
  ): void {
    this.#current = { identity };
    this.#consecutiveFailedStarts = 0;
    this.#startWaitsInARow = 0;
    this.#cannotStart = undefined;
    const negotiation = negotiationOf(initializeResponse);
    this.#log.write({
      level: "notice",
      source: LOG_SOURCE,
      message: negotiation.compatible
        ? "The link to the background service is up."
        : `The link to the background service is up and serves reads alone: ${String(negotiation.reason)}.`,
    });
    this.#link.attach(this.#helper, {
      ...this.#stateOf(
        negotiation.compatible ? { kind: "connected" } : { kind: "version_incompatible" },
      ),
      negotiation,
      startedByApp: this.#startedByApp(identity),
    });
  }

  /** Wait for a repairing or starting service. Only a missing socket warrants a launch. */
  async #connectOrStart(): Promise<ConnectionInitializeResponse> {
    this.#connectCannotStart = undefined;
    const probe = await this.#helper.connect(false);
    if (!("error" in probe)) {
      return probe.initializeResponse;
    }
    if (!isNoService(probe.error)) {
      if (probe.error.data?.type === DAEMON_REPAIRING_CODE && !this.#isBringingBack) {
        this.#reportUnlinked({ kind: "repairing", progress: repairProgressOf(probe.error) });
      }
      return this.#linkedOrThrow(await this.#helper.connect(true));
    }
    // A quit that began while the probe ran starts nothing.
    if (this.#isLettingGo()) {
      throw new Error("The app is quitting.");
    }
    const { startService } = this.#options;
    if (startService === undefined) {
      return this.#linkedOrThrow(probe);
    }
    if (!this.#isBringingBack) {
      this.#reportUnlinked({ kind: "starting" });
    }
    // A replacement may still be starting when its client helper exits.
    let started = this.#liveStartedService();
    if (started === undefined) {
      started = await startService(() => !this.#isLettingGo());
      if (this.#isLettingGo()) throw new Error("The app is quitting.");
      if (started !== undefined) this.#watchService(started);
    }
    const waited = await waitForStartedService(this.#helper, started);
    // A scheduled launch has no child to watch. Give the accepted task one more handshake
    // while its pipe is being created, without asking the scheduler to start it again.
    if (
      started === undefined &&
      "error" in waited &&
      isNoService(waited.error) &&
      waited.cannotStart === undefined &&
      (await this.#readCannotStart()) === undefined &&
      !this.#isLettingGo()
    ) {
      return this.#linkedOrThrow(await this.#helper.connect(true));
    }
    if ("error" in waited && started !== undefined) this.#endStartedService();
    return this.#linkedOrThrow(waited);
  }

  /**
   * The handshake answer of a connect that linked; rejects with the refusal of one that did not,
   * keeping why the service cannot start when the failure says.
   */
  #linkedOrThrow(outcome: ClientHelperConnectOutcome): ConnectionInitializeResponse {
    if ("error" in outcome) {
      this.#connectCannotStart = outcome.cannotStart;
      throw new DaemonRefusal(outcome.error);
    }
    return outcome.initializeResponse;
  }

  #connectedIdentity(): ProcessIdentity | undefined {
    return this.#phase === "linked" && this.#link.state.connection.kind === "connected"
      ? this.#current?.identity
      : undefined;
  }

  #startedByApp(identity: ProcessIdentity | undefined): boolean {
    return identity !== undefined && identity.processId === this.#liveStartedService()?.processId;
  }

  // Watch each launch once, even if the same process loses its socket repeatedly.
  #watchService(started: StartedService, replacing?: CurrentLink): void {
    this.#startedService = started;
    void started.whenExited().then((exit) => {
      if (this.#startedService !== started || this.#phase !== "linked") return;
      if (replacing !== undefined && this.#current === replacing) {
        const failure = new Error(
          `The background service exited before reconnecting (${describeExit(exit)})`,
        );
        void this.#replacementFailed(replacing, failure);
        return;
      }
      if (
        this.#link.state.startedByApp &&
        this.#current?.identity?.processId === started.processId
      ) {
        this.#reconnecting(true);
      }
    });
  }

  // The native client holds queued calls until it reopens the socket. Leave that client in place.
  #reconnecting(childExited = false): void {
    if (!this.#current?.isReconnecting) {
      this.#current = { identity: this.#current?.identity, isReconnecting: true };
      this.#link.report({ ...this.#link.state, connection: this.#returningConnection() });
    } else if (!childExited) return;
    // A detached child reports its own exit, which may arrive on either side of the socket loss.
    if (this.#link.state.startedByApp && !childExited) return;
    if (this.#current.identity !== undefined && this.#canReplace(this.#current)) {
      this.#scheduleStart(this.#current);
    }
  }

  #canReplace(current: CurrentLink): boolean {
    return (
      this.#phase === "linked" &&
      this.#current === current &&
      this.#options.startService !== undefined &&
      !this.#isStopRequested &&
      !this.#isErasing &&
      !this.#isRestoring &&
      this.#ending === undefined
    );
  }

  async #replaceExitedService(current: CurrentLink): Promise<void> {
    const { startService } = this.#options;
    if (startService === undefined || !this.#canReplace(current)) return;
    const { identity } = current;
    if (identity !== undefined && !this.#link.state.startedByApp) {
      let isRunning = true;
      try {
        isRunning = await isLinkedProcessRunning(this.#helper, identity);
      } catch (failure) {
        this.#logWarning(`Could not check the background service. ${describeFailure(failure)}`);
      }
      if (!this.#canReplace(current)) return;
      // The socket can close before the process exits. A found service has no child exit
      // notification, so recheck through the backoff while the client holds queued input.
      if (isRunning) {
        if (this.#startWaitsInARow < SERVICE_START_BACKOFF_MS.length) this.#scheduleStart(current);
        return;
      }
      // The first replacement starts now. Earlier identity probes cost no start retries.
      this.#startWaitsInARow = 1;
    }
    // The original process is gone. A later socket failure must never signal a reused id.
    const replacing = { identity: undefined, isReconnecting: true } as const;
    this.#current = replacing;
    try {
      const started = await startService(() => this.#canReplace(replacing));
      if (started !== undefined) this.#watchService(started, replacing);
    } catch (failure) {
      await this.#replacementFailed(replacing, failure);
    }
  }

  async #replacementFailed(replacing: CurrentLink, failure: unknown): Promise<void> {
    if (!this.#canReplace(replacing)) return;
    const cannotStart = await this.#readCannotStart();
    if (!this.#canReplace(replacing)) return;
    this.#cannotStart = cannotStart;
    this.#startFailed(failure, replacing);
  }

  // A reopened socket can reach a different process. Ignore answers from an earlier socket.
  async #reconnected(initializeResponse: ConnectionInitializeResponse): Promise<void> {
    if (!this.#current?.isReconnecting) this.#reconnecting();
    this.#clearRetry();
    const current = { identity: undefined };
    this.#current = current;
    let identity: ProcessIdentity | undefined;
    try {
      identity = await readLinkedIdentity(this.#helper, this.#logWarning);
    } catch (failure) {
      if (this.#current !== current || this.#isLettingGo()) return;
      this.#helper.closeLink();
      this.#linkLost(describeFailure(failure));
      return;
    }
    if (this.#current !== current || this.#isLettingGo()) return;
    this.#publishLink(initializeResponse, identity);
  }

  #linkLost(cause?: string): void {
    this.#clearRetry();
    this.#current = undefined;
    if (cause !== undefined) {
      this.#logWarning(`The link to the background service was lost: ${cause}.`);
    }
    if (this.#isLettingGo()) {
      return;
    }
    if (this.#isStopRequested || this.#isErasing || this.#isRestoring) {
      this.#phase = "stopped";
      this.#link.detach(this.#stateOf({ kind: "stopped" }));
      return;
    }
    this.#isBringingBack = true;
    this.#consecutiveFailedStarts = 0;
    this.#startWaitsInARow = 0;
    this.#link.detach(this.#stateOf(this.#returningConnection()));
    this.#scheduleStart();
  }

  /** The service this app started, while it has not been seen to exit. */
  #liveStartedService(): StartedService | undefined {
    const started = this.#startedService;
    return started !== undefined && !started.hasExited() ? started : undefined;
  }

  /**
   * End the service this app started, if it still runs, as one that never answered. The ending is
   * held from now, its identity read included, so the next start waits for both.
   */
  #endStartedService(): void {
    const started = this.#liveStartedService();
    if (started === undefined) {
      return;
    }
    this.#trackEnding(
      this.#helper.readProcessIdentity(started.processId).then(async (identity) => {
        if (identity !== undefined && !started.hasExited()) {
          await this.#endingOf(identity);
        }
      }),
    );
  }

  /** End the service process `identity` names at once; the next start waits for it. */
  #endProcess(identity: ProcessIdentity): void {
    this.#trackEnding(this.#endingOf(identity));
  }

  /** The helper's ending of the process `identity` names; an ending that failed is logged. */
  async #endingOf(identity: ProcessIdentity): Promise<void> {
    const outcome = await this.#helper.endDaemonProcess(identity);
    if (outcome.error !== undefined) {
      this.#logEndingFailure((outcome.error as JsonRpcError).message);
    }
  }

  /** Hold `ending` until it settles, so the next start and the quit wait for it; logs a failure. */
  #trackEnding(ending: Promise<void>): void {
    const tracked = ending.then(
      () => undefined,
      (failure: unknown) => {
        this.#logEndingFailure(failure);
      },
    );
    this.#ending = tracked;
    void tracked.then(() => {
      if (this.#ending === tracked) {
        this.#ending = undefined;
      }
    });
  }

  #logEndingFailure(failure: unknown): void {
    this.#log.write({
      level: "error",
      source: LOG_SOURCE,
      message: `Ending the background service failed: ${typeof failure === "string" ? failure : describeFailure(failure)}`,
    });
  }

  /**
   * After a `Stop`, why it did not happen, put on the link: the status file's `cannotStop`, the
   * step it says was still running when the ending failed, or the ending's own error.
   */
  async #readCannotStop(endingError: JsonRpcError | undefined): Promise<void> {
    const status = await this.#readStatusFile();
    if (status !== undefined && "cannotStop" in status) {
      this.#cannotStop = status.cannotStop;
    } else if (endingError !== undefined) {
      this.#cannotStop =
        status !== undefined && "stopping" in status
          ? { reason: "stillStopping", step: status.stopping.step }
          : { reason: "notEnded", error: endingError.message };
    }
    if (this.#cannotStop !== undefined) {
      this.#link.report({ ...this.#link.state, cannotStop: this.#cannotStop });
    }
  }

  /**
   * Why the service cannot start, kept for every state reported: as its status file says, or else
   * as the start's failed connect said.
   */
  async #readCannotStart(): Promise<DaemonCannotStart | undefined> {
    const status = await this.#readStatusFile();
    return status !== undefined && "cannotStart" in status
      ? status.cannotStart
      : this.#connectCannotStart;
  }

  /** The status file's fact; a file that cannot be read counts as none, and is logged. */
  async #readStatusFile(): Promise<ServiceStatusFile | undefined> {
    try {
      return await this.#helper.readServiceStatus();
    } catch (failure) {
      this.#logWarning(
        `The background service's status file could not be read: ${describeFailure(failure)}`,
      );
      return undefined;
    }
  }

  #startFailed(failure: unknown, reconnecting?: CurrentLink): void {
    if (this.#isLettingGo()) {
      return;
    }
    this.#consecutiveFailedStarts += 1;
    const lastError = describeFailure(failure);
    this.#log.write({
      level: "error",
      source: LOG_SOURCE,
      message: `The background service did not start: ${lastError}`,
    });
    // Saved sessions the service could not repair need the person to act before retrying.
    if (
      failure instanceof ClientAddonLoadError ||
      this.#consecutiveFailedStarts >= SERVICE_START_BACKOFF_MS.length ||
      this.#cannotStart?.reason === "savedSessionsUnrepaired"
    ) {
      this.#phase = "degraded";
      if (reconnecting !== undefined) {
        this.#current = undefined;
        this.#helper.closeLink();
      }
      this.#link.detach(
        this.#stateOf({
          kind: "degraded",
          attemptLimit: this.#consecutiveFailedStarts,
          lastError,
        }),
      );
      return;
    }
    if (reconnecting !== undefined) {
      this.#link.report({
        ...this.#link.state,
        cannotStart: this.#cannotStart,
        connection: this.#returningConnection(),
      });
    } else if (this.#isBringingBack) {
      this.#reportUnlinked(this.#returningConnection());
    } else if (this.#cannotStart !== undefined) {
      this.#reportUnlinked(this.#link.state.connection);
    }
    this.#scheduleStart(reconnecting);
  }

  #scheduleStart(reconnecting?: CurrentLink): void {
    if (reconnecting === undefined) this.#phase = "waiting";
    // A first start runs at once, so the waits after it begin at the first, as after a loss.
    const waitMs = SERVICE_START_BACKOFF_MS[this.#startWaitsInARow] ?? 0;
    this.#startWaitsInARow += 1;
    this.#retryTimer = setTimeout(() => {
      this.#retryTimer = undefined;
      if (reconnecting === undefined) void this.#attemptStart();
      else void this.#replaceExitedService(reconnecting);
    }, waitMs);
  }

  /** How a link being brought back reads: by its attempt. */
  #returningConnection(): DaemonConnection {
    return {
      kind: "transient_disconnect",
      attempt: this.#consecutiveFailedStarts + 1,
      attemptLimit: SERVICE_START_BACKOFF_MS.length,
    };
  }

  /** The state of `connection` with no service linked, and what the status file said. */
  #stateOf(connection: DaemonConnection): MainProcessState {
    return {
      ...unlinkedState(connection),
      whileSignedOut: this.#whileSignedOut,
      cannotStart: this.#cannotStart,
      cannotStop: this.#cannotStop,
    };
  }

  #reportUnlinked(connection: DaemonConnection): void {
    this.#link.report(this.#stateOf(connection));
  }

  #clearRetry(): void {
    if (this.#retryTimer !== undefined) {
      clearTimeout(this.#retryTimer);
      this.#retryTimer = undefined;
    }
  }

  // Whether the quit has begun letting the service go. A method rather than a field read, so the
  // narrowing an await crossed does not stick.
  #isLettingGo(): boolean {
    return this.#phase === "quitting" || this.#phase === "disposed";
  }
}

/**
 * Send `daemon.flush` and settle once it is answered; a refusal is an answer. Rejects when the
 * link fails under it.
 */
async function flushService(helper: DaemonSupervisorOptions["helper"]): Promise<void> {
  try {
    await helper.call("daemon.flush", {});
  } catch (failure) {
    if (!(failure instanceof DaemonRefusal)) {
      throw failure;
    }
  }
}

// Only an explicit failure before sending is proof that a lost connection prevented the erase.
function mayHaveLostReply(refusal: JsonRpcError): boolean {
  const reason = refusal.data?.fields?.["reason"];
  return isNoService(refusal) && (reason === undefined || reason === "unreachable");
}
