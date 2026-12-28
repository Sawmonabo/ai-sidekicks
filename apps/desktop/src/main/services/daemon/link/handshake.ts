import { setTimeout as pause } from "node:timers/promises";
import { HANDSHAKE_DEADLINE_MS } from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import {
  DAEMON_REPAIRING_CODE,
  type DaemonRepairingDetails,
} from "@ai-sidekicks/contracts/daemon/recovery";
import {
  CONNECTION_UNAVAILABLE_CODE,
  type JsonRpcError,
} from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import type { ClientHelperHandshake, ClientHelperLinkState } from "../client/messages.js";
import type { ClientHelperConnectOutcome, ClientHelperProcess } from "../client/process.js";
import type { ServiceStatus } from "../service/status.js";
import type { DaemonSupervisorOptions } from "../service/supervision.js";
import { describeExit, type StartedService } from "../service/start.js";
import { NOT_CONNECTED_MESSAGE } from "./status.js";

/** A call failed to connect or lost the link before receiving its reply. */
export function isConnectionUnavailable(refusal: JsonRpcError): boolean {
  return refusal.data?.type === CONNECTION_UNAVAILABLE_CODE;
}

/** Only an explicit failure before sending proves a lost connection prevented the erase. */
export function mayHaveLostReply(refusal: JsonRpcError): boolean {
  const reason = refusal.data?.fields?.["reason"];
  return isConnectionUnavailable(refusal) && (reason === undefined || reason === "unreachable");
}

/** Only a missing socket warrants a launch. A busy or repairing listener gets the
 * client's normal handshake wait, even when it stops listening during that wait. */
export async function connectOrStart(
  { helper, startService }: Pick<DaemonSupervisorOptions, "helper" | "startService">,
  repairing: (details: DaemonRepairingDetails) => void,
  launch: (
    start: NonNullable<DaemonSupervisorOptions["startService"]>,
  ) => Promise<ClientHelperConnectOutcome>,
): Promise<ClientHelperConnectOutcome> {
  const probe = await helper.connect(false);
  if (!("error" in probe)) return probe;
  if (probe.isNotListening) return startService ? launch(startService) : probe;
  if (probe.error.data?.type === DAEMON_REPAIRING_CODE) {
    const fields: unknown = probe.error.data.fields;
    repairing((fields ?? {}) as DaemonRepairingDetails);
  }
  return helper.connect(true);
}

/** Cancel the client's startup wait if the launched service exits before its handshake. */
export async function waitForStartedService(
  helper: Pick<ClientHelperProcess, "connect" | "closeLink">,
  started: StartedService | undefined,
  status: ServiceStatus,
  quitting: () => boolean,
): Promise<ClientHelperConnectOutcome> {
  if (!started) {
    const waited = await helper.connect(true);
    if (!("error" in waited) || !waited.isNotListening || waited.cannotStart !== undefined)
      return waited;
    // An accepted task can still be creating the pipe. Give it one more handshake
    // unless the service recorded a failure or the app is quitting.
    const cannotStart = await status.cannotStart();
    if (cannotStart !== undefined) return { ...waited, cannotStart };
    return quitting() ? waited : helper.connect(true);
  }
  try {
    return await Promise.race([
      helper.connect(true),
      started.whenExited().then((exit) => {
        throw new Error(
          `The background service exited before it answered its connect (${describeExit(exit)})`,
        );
      }),
    ]);
  } catch (failure) {
    helper.closeLink();
    throw failure;
  }
}

/** A reused process id no longer names the service that answered the handshake. */
export async function isLinkedProcessRunning(
  helper: Pick<ClientHelperProcess, "readProcessIdentity">,
  identity: ProcessIdentity,
): Promise<boolean> {
  const found = await helper.readProcessIdentity(identity.processId);
  return sameProcess(found, identity);
}

/** Keep the verified service identity through startup timeouts and manual retries. */
export class PendingRelease {
  #responder: ProcessIdentity | undefined;

  public constructor(public readonly version: string) {}

  public observe(handshake: ClientHelperHandshake): void {
    this.#responder = handshake.verifiedProcess;
  }

  /** A lost socket alone cannot authorize starting a replacement. */
  public async requireExited(
    helper: Pick<ClientHelperProcess, "readProcessIdentity">,
  ): Promise<void> {
    if (this.#responder && (await isLinkedProcessRunning(helper, this.#responder)))
      throw new Error("The background service is still running.");
  }

  /** Also check for a new listener or one that never completed a handshake.
   * Only an absent listener permits rollback. Leave any live service alone. */
  public async requireStopped(helper: DaemonSupervisorOptions["helper"]): Promise<void> {
    await this.requireExited(helper);
    const probe = await helper.connect(false);
    if (!("error" in probe)) {
      this.observe(probe);
      helper.closeLink();
    } else if (probe.isNotListening) return;
    throw new Error("Could not confirm the background service stopped.");
  }
}

/** The decision for a single verified connection, before it reaches any window. */
export interface LinkAdmission {
  readonly handshake: ClientHelperHandshake;
  readonly action: "attach" | "mismatch" | "takeover";
}

/** Keep the admitted handshake until its socket is lost. */
export type CurrentLink =
  | (ClientHelperHandshake & { readonly isReconnecting?: false })
  | { readonly verifiedProcess: ProcessIdentity | undefined; readonly isReconnecting: true };

/** A lifecycle-only link must not reset the supervisor's failed-start budget. */
export function isReleaseMismatch(link: CurrentLink | undefined): boolean {
  return (
    !!link && !link.isReconnecting && (link.restartOnly || !link.initializeResponse.compatible)
  );
}

/** The latest socket while startup observes the login setting. Native admission
 * has already checked its responder. A loss invalidates the earlier answer. */
export class OpeningLink {
  #current: ClientHelperHandshake | "lost" | undefined;
  #checking: AbortController | undefined;
  #loginChanged = false;

  public update(state: ClientHelperLinkState): void {
    if (state === "quiet" || state === "open") return;
    this.#checking?.abort();
    this.#current = typeof state === "object" ? state.reopened : "lost";
  }

  /** A promotion can arrive while the new service is still reporting startup. */
  public loginChanged(): void {
    this.#loginChanged = true;
  }

  public requireCurrent(handshake: ClientHelperHandshake): void {
    if (this.#current && this.#current !== handshake) throw new Error(NOT_CONNECTED_MESSAGE);
  }

  /** Ownership belongs to this responder. A change during either check invalidates it. */
  public async admit(
    initial: ClientHelperHandshake,
    { helper, loginAgent }: Pick<DaemonSupervisorOptions, "helper" | "loginAgent">,
    canStart: () => boolean,
    pending?: PendingRelease,
  ): Promise<LinkAdmission> {
    if (this.#current === "lost") throw new Error(NOT_CONNECTED_MESSAGE);
    const handshake = this.#current ?? initial;
    if (isReleaseMismatch(handshake)) return { handshake, action: "mismatch" };
    let ready = false;
    let takeover: boolean;
    do {
      this.#loginChanged = false;
      takeover = loginAgent ? await loginAgent.recheckTakeover(canStart) : false;
      this.requireCurrent(handshake);
      if (pending && !ready && !takeover) {
        await this.#waitUntilReady(helper, handshake, pending.version);
        this.requireCurrent(handshake);
        ready = true;
      }
    } while (this.#loginChanged);
    return { handshake, action: takeover ? "takeover" : "attach" };
  }

  /** The socket opens before startup recovery can fail. Count each lost attempt,
   * accepting only completed startup on this exact, still-admitted link. */
  async #waitUntilReady(
    helper: Pick<ClientHelperProcess, "call">,
    handshake: ClientHelperHandshake,
    version: string,
  ): Promise<void> {
    this.#checking = new AbortController();
    const signal = AbortSignal.any([
      this.#checking.signal,
      AbortSignal.timeout(HANDSHAKE_DEADLINE_MS),
    ]);
    let delay = 50;
    for (;;) {
      const status = await helper.call("daemon.status.read", {}, signal);
      signal.throwIfAborted();
      if (
        !sameProcess(status.processIdentity, handshake.verifiedProcess) ||
        status.version !== version
      )
        throw new Error("The background service changed during startup.");
      if (status.processState === "running" || status.processState === "degraded") return;
      if (status.processState !== "starting")
        throw new Error("The background service did not finish starting.");
      await pause(delay, undefined, { signal });
      delay = Math.min(1_000, delay * 2);
    }
  }
}

function sameProcess(found: ProcessIdentity | undefined, identity: ProcessIdentity): boolean {
  return (
    found?.processId === identity.processId &&
    found.bootId === identity.bootId &&
    found.processStartTime === identity.processStartTime
  );
}
