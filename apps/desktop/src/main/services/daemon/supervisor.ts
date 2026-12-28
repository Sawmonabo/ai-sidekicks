// The client owns handshakes, socket retries and shutdown. Main decides when to start or
// replace a service. A normal quit leaves the service, its runs and its shells running.

import type {
  DaemonDataEraseResponse,
  DaemonDataStoreUnavailableDetails,
} from "@ai-sidekicks/contracts/daemon/data";
import type { DaemonEnded, DaemonEndingOutcome } from "@ai-sidekicks/client-sdk";
import type {
  BackupListEntry,
  DaemonBackupRestoredPayload,
  OfflineBackupListing,
} from "@ai-sidekicks/contracts/daemon/backup";
import type { DaemonRepairingDetails } from "@ai-sidekicks/contracts/daemon/recovery";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import { SERVICE_START_BACKOFF_MS } from "#shared/daemon/restart-backoff.js";
import type { PreparedRestore } from "#main/operating-system/contract.js";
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
  type ClientHelperConnectOutcome,
  type ClientHelperListener,
} from "./client/process.js";
import type { ClientHelperHandshake, ClientHelperLinkState } from "./client/messages.js";
import {
  mayHaveLostReply,
  type CurrentLink,
  isLinkedProcessRunning,
  isReleaseMismatch,
  OpeningLink,
  PendingRelease,
  connectOrStart,
  type LinkAdmission,
  waitForStartedService,
} from "./link/handshake.js";
import { NOT_CONNECTED_MESSAGE, unlinkedState, type DaemonLink } from "./link/status.js";
import { flushService } from "./quit-flush.js";
import { serviceBackupList, restoreListedBackup } from "./service/backups.js";
import { ServiceStatus, type SupervisorPhase } from "./service/status.js";
import type { DaemonSupervisorOptions, ServiceEndingMethod } from "./service/supervision.js";
import { prepareRestart, waitForRelease, type IdleRestart } from "./service/idle-restart.js";
import { describeExit, type StartedService } from "./service/start.js";

const LOG_SOURCE = "main/services/daemon";
const WRONG_RELEASE = "The installed service answered with a different version.";

/** Main's supervisor of the background service. */
export class DaemonSupervisor implements ClientHelperListener {
  readonly #status: ServiceStatus;
  readonly #link: DaemonLink;
  readonly #helper: DaemonSupervisorOptions["helper"];
  readonly #options: DaemonSupervisorOptions;
  readonly #log: Pick<MainDiagnosticLog, "write">;
  #phase: SupervisorPhase = "idle";
  #current: CurrentLink | undefined;
  #startingLink: OpeningLink | undefined;
  #pendingRelease: PendingRelease | undefined;
  #maintenance: "erase" | "restore" | "update" | undefined;
  #releaseWait: AbortController | undefined;
  #withdrawRestart: AbortController | undefined;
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
  #unwatchLogin: (() => void) | undefined;
  /** Why the service cannot start, as its status file or the last connect's failure said. */
  #cannotStart: MainProcessState["cannotStart"];
  /** Why the person's last `Stop` did not happen. */
  #cannotStop: ServiceCannotStop | undefined;
  #retryTimer: ReturnType<typeof setTimeout> | undefined;
  readonly #logWarning = (message: string): void => {
    this.#log.write({ level: "warning", source: LOG_SOURCE, message });
  };

  readonly #canRefresh = (): boolean => !this.#isLettingGo() && !this.#maintenance && !this.#ending;

  public constructor(options: DaemonSupervisorOptions) {
    this.#options = options;
    this.#link = options.link;
    this.#helper = options.helper;
    this.#status = new ServiceStatus(options.helper, this.#logWarning, options.loginAgent);
    options.helper.listen(this);
    this.#log = options.log;
  }

  /** Look for the service at startup. Launch only when allowed and its listener is absent. */
  public start(): void {
    if (this.#phase !== "idle") return;
    this.#unwatchLogin = this.#options.loginAgent?.onActive(() => this.refreshLogin());
    void this.#attemptStart(true);
  }

  /** Activation and promotion of a windowless launch share one login check. */
  public refreshLogin(): void {
    this.#status.refreshLogin(
      this.#canRefresh,
      () => !this.#isStopRequested && !this.#releaseWait,
      () => {
        this.#link.report({ ...this.#link.state, whileSignedOut: this.#status.whileSignedOut });
        if (
          this.#phase === "degraded" &&
          this.#cannotStart?.reason === "turnedOffInLoginItems" &&
          !this.#options.loginAgent?.denied
        )
          this.#startNow(false);
        const current = this.#current;
        if (this.#startingLink) this.#startingLink.loginChanged();
        else if (current && !current.isReconnecting && this.#connectedIdentity())
          void this.#admitLink(current, "active");
      },
    );
  }

  /** Read the configured backups even when the service cannot open its store. */
  public async readBackups(folder?: string, signal?: AbortSignal): Promise<OfflineBackupListing> {
    if (!this.#current) return this.#options.backups.list(folder, signal);
    if (signal !== undefined || folder !== undefined)
      throw new Error("The background service is running again.");
    return serviceBackupList(this.#helper);
  }

  /** Restore a listed backup. Restart after replacement or a failed restore of a live store. */
  public async requestRestore(
    backup: BackupListEntry,
    offlineFolder?: string | null,
  ): Promise<DaemonBackupRestoredPayload> {
    if (this.#maintenance || this.#ending !== undefined) {
      throw new Error("The background service is already stopping or replacing its data.");
    }
    if (this.#phase !== "linked" && this.#phase !== "degraded" && this.#phase !== "stopped") {
      throw new Error("Wait for the background service to finish starting, then try again.");
    }
    const current = this.#current;
    if (
      (offlineFolder === undefined) !== (current !== undefined) ||
      (current !== undefined && this.#connectedIdentity() === undefined)
    ) {
      throw new Error("The background service changed. Choose a backup again.");
    }
    this.#maintenance = "restore";
    let shouldRestart = false;
    try {
      const restored = await restoreListedBackup(this.#options, backup, {
        list: () => this.readBackups(offlineFolder ?? undefined),
        isCurrent: () => current === this.#current,
        quitting: () => this.#isLettingGo(),
        stop:
          current &&
          (async () => {
            await this.#endService("daemon.stop");
            shouldRestart = true;
          }),
      });
      shouldRestart = true;
      return restored;
    } finally {
      this.#maintenance = undefined;
      if (shouldRestart || (current !== undefined && this.#current === undefined))
        this.#startNow(false);
    }
  }

  /** Retry immediately with a full set of attempts when no start or link is active. */
  public requestStart(): void {
    this.#startNow(true);
  }

  /** An install needs a completed service startup before a link can open the desktop. */
  public requireReadyRelease(version: string): void {
    this.#pendingRelease = new PendingRelease(version);
  }

  /** Keep the client through socket retries and replace a service that exits or stops answering. */
  public linkStateChanged(state: ClientHelperLinkState): void {
    if (typeof state === "object") this.#pendingRelease?.observe(state.reopened);
    if (this.#phase === "starting") this.#startingLink?.update(state);
    if (this.#phase !== "linked" || state === "quiet" || state === "open") return;
    this.#startingLink?.update("down");
    this.#startingLink = undefined;
    if (this.#releaseWait) {
      this.#helper.closeLink();
      this.#linkLost();
      return;
    }
    if (typeof state === "object") {
      this.#clearRetry();
      this.#current = state.reopened;
      void this.#admitLink(state.reopened, "reopened");
      return;
    }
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
    const identity = this.#current?.verifiedProcess;
    this.#helper.closeLink();
    if (
      this.#maintenance !== "erase" &&
      this.#maintenance !== "update" &&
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
    if (this.#phase === "starting") this.#startingLink?.update("down");
    if (this.#phase === "linked") {
      this.#linkLost("the client helper exited");
    }
  }

  /** Stop or restart the service. Reject with a DaemonRefusal if the ending fails. */
  public async endService(method: ServiceEndingMethod, waitId?: string): Promise<DaemonEnded> {
    if (this.#maintenance) {
      throw new Error("The service is already updating or replacing its data.");
    }
    const { connection } = this.#link.state;
    if (this.#releaseWait || waitId !== undefined) {
      const selected = this.#current?.verifiedProcess;
      if (
        !selected ||
        method !== "daemon.restart" ||
        connection.kind !== "waitingForWork" ||
        connection.waitId !== waitId ||
        this.#ending
      )
        throw new Error(NOT_CONNECTED_MESSAGE);
      this.#releaseWait?.abort();
      return this.#endService(method, selected);
    }
    return this.#endService(method);
  }

  /** Keep admission open until the daemon closes it. Only install after that same process exits. */
  public async restartWhenIdle(request: IdleRestart): Promise<boolean> {
    const identity = this.#connectedIdentity();
    if (!identity || this.#maintenance || this.#ending) throw new Error(NOT_CONNECTED_MESSAGE);
    this.#maintenance = "update";
    this.#withdrawRestart = new AbortController();
    let handedOff = false;
    let release: (() => void) | undefined;
    try {
      const signal = AbortSignal.any([request.signal, this.#withdrawRestart.signal]);
      release = await prepareRestart(
        this.#options,
        identity,
        request,
        signal,
        () => this.#connectedIdentity() === identity,
      );
      if (!release) return false;
      await this.#finishIdleRestart(identity);
      if (this.#isLettingGo()) return false;
      await request.install();
      handedOff = true;
      return true;
    } finally {
      this.#withdrawRestart = undefined;
      if (!handedOff) {
        release?.();
        this.#maintenance = undefined;
        if (!this.#current) this.#startNow(false);
        else if (this.#current.isReconnecting) this.#endingFailed();
      }
    }
  }

  /** Exclude retries and data replacement while putting back a failed installation. */
  public async rollbackInstall(prepare: () => Promise<PreparedRestore>): Promise<void> {
    await this.#ending;
    const pending = this.#pendingRelease;
    if (this.#phase !== "degraded" || !this.#canRefresh() || !pending)
      throw new Error("The service changed.");
    if (this.#liveStartedService()) throw new Error("The background service is still running.");
    this.#maintenance = "update";
    try {
      await pending.requireExited(this.#helper);
      const restore = await prepare();
      await pending.requireStopped(this.#helper);
      await this.#helper.withStoppedService(() => {
        if (this.#isLettingGo()) throw new Error("The app is quitting.");
        return restore();
      });
    } finally {
      this.#maintenance = undefined;
    }
  }

  /** Wait for the erase's own shutdown. Killing a disconnected service could interrupt deletion. */
  public async requestErase(): Promise<DaemonDataEraseResponse> {
    const identity = this.#connectedIdentity();
    if (identity === undefined) throw new Error(NOT_CONNECTED_MESSAGE);
    if (this.#maintenance || this.#ending !== undefined) {
      throw new Error("The service is already stopping or replacing its data.");
    }
    this.#maintenance = "erase";
    try {
      await this.#options.prepareErase();
      if (this.#connectedIdentity() !== identity) {
        throw new Error("The background service changed before the erase. Try again.");
      }
    } catch (failure) {
      this.#maintenance = undefined;
      if (this.#current === undefined) this.#startNow(false);
      throw failure;
    }
    const request = Promise.resolve().then(() => this.#helper.call("daemon.data.erase", {}));
    this.#trackEnding(
      request
        .then(
          (result) => this.#options.finishErase(result, this.#helper.waitForDaemonErase(identity)),
          (failure: unknown) => {
            if (failure instanceof DaemonRefusal && !mayHaveLostReply(failure.refusal)) {
              this.#maintenance = undefined;
              if (this.#current === undefined) this.#startNow(false);
              return;
            }
            // A lost reply can race the erase. Never signal or replace the service in this case.
            return this.#options.finishErase(undefined, this.#helper.waitForDaemonErase(identity));
          },
        )
        .finally(() => {
          this.#maintenance = undefined;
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

  /** Flush the live link and await any ending within the quit's bound. A quit
   * interrupting a restart leaves no new service. */
  public async flushAtQuit(): Promise<void> {
    this.#phase = "quitting";
    this.#releaseWait?.abort();
    this.#withdrawRestart?.abort();
    this.#clearRetry();
    try {
      if (this.#current !== undefined && this.#maintenance !== "erase") {
        await flushService(this.#helper);
      }
    } finally {
      // The ending's signals are due while main runs, whatever the flush did; a quit before them
      // would leave a hung service running.
      await this.#ending;
      await this.dispose();
    }
  }

  /** Stop retries and close the client helper without signaling the service. */
  public dispose(): Promise<void> {
    this.#phase = "disposed";
    this.#releaseWait?.abort();
    this.#withdrawRestart?.abort();
    this.#unwatchLogin?.();
    this.#clearRetry();
    this.#current = undefined;
    this.#helper.dispose();
    return Promise.resolve();
  }

  #startNow(freshStart: boolean): void {
    if (this.#maintenance) return;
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
    void this.#attemptStart(freshStart);
  }

  #finishIdleRestart(identity: ProcessIdentity): Promise<void> {
    this.#helper.closeLink();
    this.#linkLost();
    const drained = this.#helper.endDaemonProcess(identity, "idleRestart").then((outcome) => {
      if (outcome.end === undefined) throw new DaemonRefusal(outcome.error as JsonRpcError);
    });
    this.#trackEnding(drained);
    return drained;
  }

  async #endService(method: ServiceEndingMethod, selected?: ProcessIdentity): Promise<DaemonEnded> {
    if (this.#current === undefined || this.#isLettingGo()) {
      throw new Error(NOT_CONNECTED_MESSAGE);
    }
    const isStop = method === "daemon.stop";
    // Set before anything is sent, so a loss landing before the ending settles reads as the stop.
    this.#isStopRequested = isStop;
    this.#cannotStop = undefined;
    // Explicit Restart resumes from the observation made now. A later Stop
    // must still prevent replacement after the ending finishes.
    const ending = isStop
      ? this.#helper.endDaemon("stop", this.#maintenance === "restore" ? "restore" : undefined)
      : this.#helper.wasStopped(true).then(() => this.#helper.endDaemon("restart", selected));
    this.#trackEnding(ending.then(() => undefined));
    let outcome: DaemonEndingOutcome;
    try {
      outcome = await ending;
    } catch (failure) {
      this.#endingFailed();
      throw failure;
    }
    // The client's own socket would otherwise keep retrying the service we just ended.
    if (outcome.end !== undefined && this.#phase === "linked") {
      this.#helper.closeLink();
      this.#linkLost();
    }
    if (isStop) {
      this.#cannotStop = await this.#status.cannotStop(outcome.error as JsonRpcError | undefined);
      if (this.#cannotStop !== undefined) {
        this.#link.report({ ...this.#link.state, cannotStop: this.#cannotStop });
      }
    }
    if (outcome.end === undefined) {
      // The ending failed: the service may still run, and its link with it.
      this.#endingFailed();
      throw new DaemonRefusal(outcome.error as JsonRpcError);
    }
    return outcome.end;
  }

  // A refusal or helper exit cannot confirm a stop. If the link was lost,
  // resume supervision against the original baseline, including any accepted Stop.
  #endingFailed(): void {
    this.#isStopRequested = false;
    if (this.#phase === "stopped") this.#linkLost();
    else if (this.#current?.isReconnecting && this.#phase === "linked") {
      this.#clearRetry();
      this.#scheduleStart(this.#current);
    }
  }

  async #attemptStart(freshStart = false): Promise<void> {
    this.#phase = "starting";
    this.#cannotStart = undefined;
    const opening = new OpeningLink();
    this.#startingLink = opening;
    if (!this.#isBringingBack) this.#reportUnlinked({ kind: "connecting" });
    // A service being ended still holds the data folder, so a new one would refuse to start.
    await this.#ending;
    if (this.#isLettingGo()) return;
    let handshake: ClientHelperHandshake;
    try {
      if (await this.#helper.wasStopped(freshStart)) return this.#manualStop();
      if (freshStart) await this.#options.loginAgent?.observe(this.#canRefresh);
      if (this.#isLettingGo()) return;
      const outcome = await connectOrStart(
        this.#options,
        (details) => this.repairing(details),
        (start) => this.#launch(start),
      );
      if ("error" in outcome) {
        if (await this.#helper.wasStopped()) return this.#manualStop();
        this.#cannotStart =
          outcome.cannotStart ??
          (outcome.isNotListening ? await this.#status.cannotStart() : undefined);
        throw new DaemonRefusal(outcome.error);
      }
      handshake = outcome;
      this.#pendingRelease?.observe(handshake);
    } catch (failure) {
      if (!(failure instanceof ClientAddonLoadError)) await this.#status.readSetting();
      this.#cannotStart ??= this.#status.loginRefusal();
      this.#startFailed(failure);
      return;
    }
    await this.#status.readSetting();
    await this.#admitLink(handshake, opening);
  }

  async #admitLink(
    initial: ClientHelperHandshake,
    source: OpeningLink | "active" | "reopened",
  ): Promise<void> {
    const opening = source instanceof OpeningLink ? source : new OpeningLink();
    this.#startingLink = opening;
    const current = () =>
      this.#startingLink === opening &&
      !this.#isLettingGo() &&
      (source instanceof OpeningLink || this.#current === initial);
    const canStart = () =>
      current() && this.#canRefresh() && !this.#isStopRequested && !this.#releaseWait;
    let admission: LinkAdmission;
    try {
      admission = await opening.admit(initial, this.#options, canStart, this.#pendingRelease);
      if (!current()) return;
      opening.requireCurrent(admission.handshake);
      if (source === "active" && (admission.action !== "takeover" || !canStart())) return;
      if (admission.action === "takeover" && !canStart()) throw new Error(NOT_CONNECTED_MESSAGE);
    } catch (failure) {
      if (!current()) return;
      if (source === "active") return this.#logWarning(describeFailure(failure));
      this.#helper.closeLink();
      if (source === "reopened") return this.#linkLost(describeFailure(failure));
      return this.#startFailed(failure);
    } finally {
      if (this.#startingLink === opening) this.#startingLink = undefined;
    }
    this.#phase = "linked";
    this.#isBringingBack = false;
    this.#cannotStop = undefined;
    const { handshake, action } = admission;
    const { verifiedProcess: identity, initializeResponse } = handshake;
    this.#current = handshake;
    this.#cannotStart = undefined;
    const startedByApp = identity.processId === this.#liveStartedService()?.processId;
    if (action !== "attach") {
      if (action === "mismatch" && startedByApp) {
        this.#helper.closeLink();
        this.#current = undefined;
        this.#phase = "starting";
        this.#link.detach(this.#stateOf({ kind: "starting" }));
        this.#endProcess(identity);
        void this.#ending?.then(() => this.#startFailed(new Error(WRONG_RELEASE)));
        return;
      }
      this.#releaseWait = waitForRelease(this.#options, handshake, this.#logWarning, () =>
        this.#finishIdleRestart(identity),
      );
      return;
    }
    this.#pendingRelease = undefined;
    this.#consecutiveFailedStarts = 0;
    this.#startWaitsInARow = 0;
    this.#log.write({
      level: "notice",
      source: LOG_SOURCE,
      message: "The link to the background service is up.",
    });
    this.#link.attach(this.#helper, {
      ...this.#stateOf({ kind: "connected" }),
      deviceId: initializeResponse.deviceId,
      startedByApp,
    });
  }

  async #launch(
    startService: NonNullable<DaemonSupervisorOptions["startService"]>,
  ): Promise<ClientHelperConnectOutcome> {
    if (this.#isLettingGo()) throw new Error("The app is quitting.");
    if (!this.#isBringingBack) this.#reportUnlinked({ kind: "starting" });
    // A replacement may still be starting when its client helper exits.
    let started = this.#liveStartedService();
    if (started === undefined) {
      if (this.#pendingRelease) await this.#pendingRelease.requireExited(this.#helper);
      try {
        started = await startService(() => !this.#isLettingGo());
      } catch (failure) {
        this.#cannotStart = await this.#status.cannotStart(failure);
        throw failure;
      }
      if (this.#isLettingGo()) throw new Error("The app is quitting.");
      if (started !== undefined) this.#watchService(started);
    }
    let waited: ClientHelperConnectOutcome;
    try {
      waited = await waitForStartedService(this.#helper, started, this.#status, () =>
        this.#isLettingGo(),
      );
    } catch (failure) {
      if (started?.hasExited()) this.#cannotStart = await this.#status.cannotStart(failure);
      throw failure;
    }
    if (started && "error" in waited && !this.#pendingRelease) this.#endStartedService();
    return waited;
  }

  #connectedIdentity(): ProcessIdentity | undefined {
    return this.#phase === "linked" && this.#link.state.connection.kind === "connected"
      ? this.#current?.verifiedProcess
      : undefined;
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
        this.#current?.verifiedProcess?.processId === started.processId
      ) {
        this.#reconnecting(true);
      }
    });
  }

  // The native client holds queued calls until it reopens the socket. Leave that client in place.
  #reconnecting(childExited = false): void {
    if (!this.#current?.isReconnecting) {
      this.#current = { verifiedProcess: this.#current?.verifiedProcess, isReconnecting: true };
      this.#link.report({ ...this.#link.state, connection: this.#returningConnection() });
    } else if (!childExited) return;
    // A detached child reports its own exit, which may arrive on either side of the socket loss.
    if (this.#link.state.startedByApp && !childExited) return;
    if (this.#current.verifiedProcess !== undefined && this.#canReplace(this.#current)) {
      this.#scheduleStart(this.#current);
    }
  }

  #canReplace(current: CurrentLink): boolean {
    return (
      this.#phase === "linked" &&
      this.#current === current &&
      this.#options.startService !== undefined &&
      !this.#isStopRequested &&
      !this.#maintenance &&
      this.#ending === undefined
    );
  }

  async #replaceExitedService(current: CurrentLink): Promise<void> {
    const { startService } = this.#options;
    if (startService === undefined || !this.#canReplace(current)) return;
    const { verifiedProcess: identity } = current;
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
    const replacing = { verifiedProcess: undefined, isReconnecting: true } as const;
    this.#current = replacing;
    try {
      const stopped = await this.#helper.wasStopped();
      if (!this.#canReplace(replacing)) return;
      if (stopped) return this.#manualStop();
      const started = await startService(() => this.#canReplace(replacing));
      if (started !== undefined) this.#watchService(started, replacing);
    } catch (failure) {
      await this.#replacementFailed(replacing, failure);
    }
  }

  async #replacementFailed(replacing: CurrentLink, failure: unknown): Promise<void> {
    if (!this.#canReplace(replacing)) return;
    const cannotStart = await this.#status.cannotStart(failure);
    if (!this.#canReplace(replacing)) return;
    this.#cannotStart = cannotStart;
    this.#startFailed(failure, replacing);
  }

  #manualStop(): void {
    this.#isStopRequested = true;
    this.#cannotStart = undefined;
    this.#helper.closeLink();
    this.#linkLost();
  }

  #linkLost(cause?: string): void {
    const mismatch = isReleaseMismatch(this.#current);
    this.#releaseWait?.abort();
    this.#releaseWait = undefined;
    this.#startingLink?.update("down");
    this.#startingLink = undefined;
    this.#clearRetry();
    this.#current = undefined;
    if (cause !== undefined) {
      this.#logWarning(`The link to the background service was lost: ${cause}.`);
    }
    if (this.#isLettingGo()) return;
    if (this.#isStopRequested || this.#maintenance) {
      this.#phase = "stopped";
      this.#link.detach(this.#stateOf({ kind: "stopped" }));
      return;
    }
    this.#isBringingBack = true;
    if (mismatch) return this.#startFailed(new Error(WRONG_RELEASE));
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
    if (await this.#helper.wasStopped()) return;
    const outcome = await this.#helper.endDaemonProcess(identity, "unresponsive");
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

  #startFailed(failure: unknown, reconnecting?: CurrentLink): void {
    this.#startingLink = undefined;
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
      this.#cannotStart?.reason === "turnedOffInLoginItems" ||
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
      whileSignedOut: this.#status.whileSignedOut,
      cannotStart: this.#cannotStart,
      cannotStop: this.#cannotStop,
    };
  }

  #reportUnlinked(connection: DaemonConnection): void {
    this.#link.report(this.#stateOf(connection));
  }

  #clearRetry(): void {
    clearTimeout(this.#retryTimer);
    this.#retryTimer = undefined;
  }

  // Whether the quit has begun letting the service go. A method rather than a field read, so the
  // narrowing an await crossed does not stick.
  #isLettingGo(): boolean {
    return this.#phase === "quitting" || this.#phase === "disposed";
  }
}
