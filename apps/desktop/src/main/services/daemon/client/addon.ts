// What the client helper uses of the daemon client's Node-API addon: its one connect, the wait for
// a daemon that is starting, the client a connect answers with, the client's ending of the
// service, a process's identity, the saved service status and the flush bound.

import type {
  DaemonClient,
  DaemonEndingOutcome,
  DaemonEndingRequest,
  InstallerUpdate,
  LoginAgentAction,
} from "@ai-sidekicks/client-sdk";
import type { DaemonRepairingDetails } from "@ai-sidekicks/contracts/daemon/recovery";
import type { DaemonCannotStart } from "@ai-sidekicks/contracts/daemon/service-status";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ClientHelperHandshake, ClientHelperLinkState, LoginAgentState } from "./messages.js";

/** What the helper uses of the daemon client the addon connects. */
export type ClientHelperDaemonClient = Pick<
  DaemonClient,
  | "answerDaemonRequests"
  | "call"
  | "cancelCall"
  | "subscribe"
  | "cancelStream"
  | "openShellInput"
  | "close"
> &
  Partial<Pick<DaemonClient, "selectMachine" | "reconnect">>;

/**
 * A connect's answer from the addon: the client and the daemon's handshake answer, or the error
 * and, when the failure says, why the service cannot start.
 */
export interface ClientHelperConnectAnswer extends Partial<ClientHelperHandshake> {
  /** The native client found no listener on the local socket. */
  readonly isNotListening: boolean;
  readonly client?: ClientHelperDaemonClient;
  readonly error?: JsonRpcError;
  readonly cannotStart?: DaemonCannotStart;
}

/**
 * What the helper uses of the addon: its one connect, its wait for a daemon that is starting, which
 * hands each answer that the daemon is repairing to `onRepairing`, the client's ending, the read of
 * a process's identity, the saved service status, and the flush bound.
 */
export interface ClientHelperAddon {
  readonly instance: {
    connect(
      presentsToken: boolean,
      onState: (state: ClientHelperLinkState) => void,
      lastStop?: string,
    ): Promise<ClientHelperConnectAnswer>;
    waitForDaemon(
      presentsToken: boolean,
      onState: (state: ClientHelperLinkState) => void,
      onRepairing: (details: DaemonRepairingDetails) => void,
      lastStop?: string,
    ): Promise<ClientHelperConnectAnswer>;
    /** Invalidate this lifetime synchronously, including any pending native wait. */
    cancelLink(): void;
    endDaemon(
      request: DaemonEndingRequest,
      presentsToken: boolean,
      selectedJson?: string,
    ): Promise<DaemonEndingOutcome>;
    startScheduledService(program: string, lastStop?: string): Promise<boolean>;
    setUpdateHold(acquire: boolean): Promise<void>;
    readManualStop(previous?: string): Promise<string | null>;
    loginAgent(action: LoginAgentAction, previous?: string): Promise<LoginAgentState | null>;
    whileSignedOut(): Promise<unknown>;
    withdrawBanner(momentId: string, groupId: string): Promise<void>;
    /** Returns null when no status exists. Rejects unsafe or unreadable records. */
    readServiceStatus(): Promise<unknown>;
  };
  /** The installed package's update instructions, or null for the app's own updater. */
  readInstallerUpdate(program: string): Promise<InstallerUpdate | null>;
  /** Takes the identity as the JSON the addon reads. */
  endDaemonProcess(
    processIdentityJson: string,
    afterIdleRestart: boolean,
  ): Promise<DaemonEndingOutcome>;
  /** Waits for an erasing service without sending any signal. */
  waitForDaemonErase(processIdentityJson: string): Promise<DaemonEndingOutcome>;
  /** The identity as JSON, or `null` when no process holds the id; throws the system's error. */
  readProcessIdentity(processId: number): string | null;
  readonly DAEMON_FLUSH_WAIT_MS: number;
}

/** A client without an identity and release check must never serve the desktop. */
export function desktopHandshake(answer: ClientHelperConnectAnswer): ClientHelperHandshake {
  const { initializeResponse, verifiedProcess, restartOnly } = answer;
  if (!verifiedProcess || !initializeResponse || restartOnly === undefined) {
    throw new Error("The service did not verify its release.");
  }
  return {
    initializeResponse,
    verifiedProcess,
    restartOnly,
  };
}
