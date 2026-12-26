import type {
  DaemonRepairingDetails,
  DaemonRepairProgress,
} from "@ai-sidekicks/contracts/daemon/recovery";
import {
  CONNECTION_UNAVAILABLE_CODE,
  type JsonRpcError,
} from "@ai-sidekicks/contracts/jsonrpc/message";
import {
  CURRENT_PROTOCOL_VERSION,
  NEGOTIATION_REASON_CEILING_EXCEEDED,
  NEGOTIATION_REASON_FLOOR_EXCEEDED,
  type ConnectionInitializeResponse,
} from "@ai-sidekicks/contracts/jsonrpc/negotiation";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import type { MainProcessNegotiation } from "#shared/daemon/status-topic.js";
import { describeFailure } from "#shared/failure-message.js";
import {
  DaemonRefusal,
  type ClientHelperConnectOutcome,
  type ClientHelperProcess,
} from "../client/process.js";
import { describeExit, type StartedService } from "../service/start.js";

/** A call failed to connect or lost the link before receiving its reply. */
export function isConnectionUnavailable(refusal: JsonRpcError): boolean {
  return refusal.data?.type === CONNECTION_UNAVAILABLE_CODE;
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
  return (
    found?.processId === identity.processId &&
    found.bootId === identity.bootId &&
    found.processStartTime === identity.processStartTime
  );
}

/** Read the process behind this socket. Only a child of this launch can be ended on timeout. */
export async function readLinkedIdentity(
  helper: Pick<ClientHelperProcess, "facts" | "call" | "readProcessIdentity">,
  logWarning: (message: string) => void,
  started?: StartedService,
  onTimeout?: () => void,
): Promise<ProcessIdentity | undefined> {
  const { handshakeDeadlineMs } = await helper.facts();
  try {
    const linked = await settleWithin(helper.call("daemon.status.read", {}), handshakeDeadlineMs);
    if (!linked.isSettled) {
      if (started !== undefined) onTimeout?.();
      throw new Error(
        `The background service did not answer daemon.status.read within ` +
          `${String(handshakeDeadlineMs / 1000)} seconds`,
      );
    }
    return linked.value.processIdentity;
  } catch (failure) {
    if (!(failure instanceof DaemonRefusal) || isConnectionUnavailable(failure.refusal))
      throw failure;
    logWarning("The background service did not name its process: " + describeFailure(failure));
    if (started === undefined || started.hasExited()) return;
    const identity = await helper.readProcessIdentity(started.processId);
    return started.hasExited() ? undefined : identity;
  }
}

/** What the handshake settled, as the status topic carries it. */
export function negotiationOf(response: ConnectionInitializeResponse): MainProcessNegotiation {
  return {
    compatible: response.compatible,
    deviceId: response.deviceId,
    daemonProtocolVersion: response.protocolVersion,
    appProtocolVersion: CURRENT_PROTOCOL_VERSION,
    daemonSupportedProtocols: response.daemonSupportedProtocols ?? [],
    reason: response.reason,
    // Too old for the service is the app's update to make; too new is the service's.
    behind:
      response.reason === NEGOTIATION_REASON_FLOOR_EXCEEDED
        ? "app"
        : response.reason === NEGOTIATION_REASON_CEILING_EXCEEDED
          ? "service"
          : undefined,
  };
}

/**
 * Settles with `promise`'s value, or as unsettled once `waitMs` has passed; rejects with its
 * failure when that comes first. A failure after the wait is left to the caller's own handling.
 */
async function settleWithin<T>(
  promise: Promise<T>,
  waitMs: number,
): Promise<{ readonly isSettled: true; readonly value: T } | { readonly isSettled: false }> {
  let waitTimer: ReturnType<typeof setTimeout> | undefined;
  const waitEnded = new Promise<{ readonly isSettled: false }>((resolve) => {
    waitTimer = setTimeout(() => {
      resolve({ isSettled: false });
    }, waitMs);
  });
  try {
    return await Promise.race([
      promise.then((value) => ({ isSettled: true, value }) as const),
      waitEnded,
    ]);
  } finally {
    clearTimeout(waitTimer);
  }
}
