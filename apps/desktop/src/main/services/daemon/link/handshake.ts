import { setTimeout as pause } from "node:timers/promises";
import { HANDSHAKE_DEADLINE_MS } from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type {
  DaemonRepairingDetails,
  DaemonRepairProgress,
} from "@ai-sidekicks/contracts/daemon/recovery";
import {
  CONNECTION_UNAVAILABLE_CODE,
  type JsonRpcError,
} from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import type { ClientHelperHandshake, ClientHelperLinkState } from "../client/messages.js";
import type { ClientHelperConnectOutcome, ClientHelperProcess } from "../client/process.js";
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

/** The count a repairing handshake carries in its refusal. */
export function repairProgressOf(refusal: JsonRpcError): DaemonRepairProgress | undefined {
  const fields: unknown = refusal.data?.fields;
  return (fields as DaemonRepairingDetails | undefined)?.progress;
}

/** Cancel the client's startup wait if the launched service exits before its handshake. */
export async function waitForStartedService(
  helper: Pick<ClientHelperProcess, "connect" | "closeLink">,
  started: StartedService | undefined,
): Promise<ClientHelperConnectOutcome> {
  if (started === undefined) return helper.connect(true);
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

/** Only a same-release, compatible responder can open the desktop. */
export function requiresRestart(handshake: ClientHelperHandshake): boolean {
  return handshake.restartOnly || !handshake.initializeResponse.compatible;
}

/** One link and the service process it reaches, when known. */
export interface CurrentLink {
  readonly identity: ProcessIdentity | undefined;
  readonly isReconnecting?: true;
}

/** The latest socket while startup observes the login setting. Native admission
 * has already checked its responder. A loss invalidates the earlier answer. */
export class OpeningLink {
  #current: ClientHelperHandshake | "lost" | undefined;
  #checking: AbortController | undefined;

  public update(state: ClientHelperLinkState): void {
    if (state === "quiet" || state === "open") return;
    this.#checking?.abort();
    this.#current = typeof state === "object" ? state.reopened : "lost";
  }

  /** The socket opens before startup recovery can fail. Count each lost attempt,
   * accepting only a running response from this exact, still-admitted link. */
  public async waitUntilReady(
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
      if (status.processState === "running") return;
      if (status.processState !== "starting")
        throw new Error("The background service did not finish starting.");
      await pause(delay, undefined, { signal });
      delay = Math.min(1_000, delay * 2);
    }
  }

  public current(initial: ClientHelperHandshake): ClientHelperHandshake {
    if (this.#current === "lost") throw new Error(NOT_CONNECTED_MESSAGE);
    return this.#current ?? initial;
  }
}

function sameProcess(found: ProcessIdentity | undefined, identity: ProcessIdentity): boolean {
  return (
    found?.processId === identity.processId &&
    found.bootId === identity.bootId &&
    found.processStartTime === identity.processStartTime
  );
}
