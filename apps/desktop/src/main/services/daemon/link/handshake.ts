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
import type { ClientHelperHandshake, ClientHelperLinkState } from "../client/messages.js";
import {
  DaemonRefusal,
  type ClientHelperConnectOutcome,
  type ClientHelperProcess,
} from "../client/process.js";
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
  return (
    found?.processId === identity.processId &&
    found.bootId === identity.bootId &&
    found.processStartTime === identity.processStartTime
  );
}

/** One link and the service process it reaches, when known. */
export interface CurrentLink {
  readonly identity: ProcessIdentity | undefined;
  readonly isReconnecting?: true;
}

/** One socket's negotiation and the identity of its responder when available. */
export interface LinkedService {
  readonly handshake: ClientHelperHandshake;
  readonly identity: ProcessIdentity | undefined;
}

/** The latest socket during one start. A lost socket needs a new handshake before use. */
export class OpeningLink {
  #current: ClientHelperHandshake | "reconnecting" | "ended" | undefined;
  #changed = Promise.withResolvers<undefined>();

  public update(state: ClientHelperLinkState): void {
    if (state === "quiet" || state === "open") return;
    this.#current =
      typeof state === "object" ? state.reopened : state === "reconnecting" ? state : "ended";
    this.#changed.resolve(undefined);
    this.#changed = Promise.withResolvers<undefined>();
  }

  public isCurrent(linked: LinkedService): boolean {
    return this.#current === linked.handshake;
  }

  /** Use the scheduled identity already verified before replay. Each replacement
   * socket during startup shares the original identity deadline. */
  public async readIdentity(
    initial: ClientHelperHandshake,
    helper: Pick<ClientHelperProcess, "facts" | "call" | "readProcessIdentity">,
    logWarning: (message: string) => void,
    started?: StartedService,
    onTimeout?: () => void,
  ): Promise<LinkedService> {
    this.#current ??= initial;
    const first = this.#latest();
    if (first !== "reconnecting" && first.verifiedProcess !== null) {
      return { handshake: first, identity: first.verifiedProcess };
    }
    const { handshakeDeadlineMs } = await helper.facts();
    const timeout = new Error(
      `The background service did not answer daemon.status.read within ` +
        `${String(handshakeDeadlineMs / 1000)} seconds`,
    );
    const deadline = Promise.withResolvers<never>();
    const timer = setTimeout(() => deadline.reject(timeout), handshakeDeadlineMs);
    try {
      for (;;) {
        const handshake = this.#latest();
        const changed = this.#changed.promise;
        if (handshake === "reconnecting") {
          await Promise.race([changed, deadline.promise]);
          continue;
        }
        if (handshake.verifiedProcess !== null) {
          return { handshake, identity: handshake.verifiedProcess };
        }
        const read = new AbortController();
        try {
          const status = await Promise.race([
            helper.call("daemon.status.read", {}, read.signal),
            changed,
            deadline.promise,
          ]);
          if (status !== undefined && handshake === this.#current) {
            return { handshake, identity: status.processIdentity };
          }
        } catch (failure) {
          if (failure === timeout) {
            if (handshake === this.#current && started !== undefined) onTimeout?.();
            throw failure;
          }
          if (handshake !== this.#current) continue;
          if (!(failure instanceof DaemonRefusal) || isConnectionUnavailable(failure.refusal))
            throw failure;
          logWarning(
            "The background service did not name its process: " + describeFailure(failure),
          );
          if (started === undefined || started.hasExited())
            return { handshake, identity: undefined };
          const identity = await Promise.race([
            helper.readProcessIdentity(started.processId),
            changed,
            deadline.promise,
          ]);
          if (handshake === this.#current) {
            return { handshake, identity: started.hasExited() ? undefined : identity };
          }
        } finally {
          // The deadline can expire while this link still has the read queued.
          read.abort();
        }
      }
    } finally {
      clearTimeout(timer);
    }
  }

  #latest(): ClientHelperHandshake | "reconnecting" {
    if (this.#current === undefined || this.#current === "ended") {
      throw new Error(NOT_CONNECTED_MESSAGE);
    }
    return this.#current;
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
