// Starting the background service as the person's own process, never the app's child: detached
// into its own session, its standard streams connected to nothing, and the handle released, so
// the service, its runs and its shells keep running when the app quits, is killed, or crashes.
// Main reaches it only through its socket, and ends it only through the client's ending.

import { ISOLATED_SERVICE_MODE } from "@ai-sidekicks/contracts/daemon/lifecycle";
import {
  startDetachedProgram,
  type DaemonOperatingSystem,
} from "#main/operating-system/detached.js";
import { privateServiceHome } from "#main/operating-system/ownership.js";
import { signalWords } from "#shared/signal-words.js";

import type { ServiceProgram } from "./program.js";

/** Test launch switch that leaves the service lifecycle with the harness. */
export const EXTERNALLY_MANAGED_SERVICE_ENV = "SIDEKICKS_SERVICE_EXTERNALLY_MANAGED";

/** A private service home for an unpackaged launch, independent of account and shell settings. */
export const ISOLATED_HOME_ENV = "SIDEKICKS_ISOLATED_HOME";

/** One private launch shared by the client, the service and its offline commands. */
export interface IsolatedService {
  readonly home: string;
  readonly environment: Record<string, string>;
  readonly isExternallyManaged: boolean;
}

/** Select the instance before opening the profile. Never fall back to the account on bad input. */
export function resolveIsolatedService(
  environment: NodeJS.ProcessEnv,
  isPackaged: boolean,
  daemon: DaemonOperatingSystem,
): IsolatedService | undefined {
  const requestedHome = environment[ISOLATED_HOME_ENV];
  const isExternallyManaged = environment[EXTERNALLY_MANAGED_SERVICE_ENV] === "1";
  if (requestedHome === undefined && !isExternallyManaged) return undefined;
  if (isPackaged || requestedHome === undefined) {
    throw new Error("A private background service needs an unpackaged app and an absolute home.");
  }
  const home = privateServiceHome(requestedHome, daemon.isAbsoluteLocalPath);
  return { home, environment: daemon.privateServiceEnvironment(home), isExternallyManaged };
}

/**
 * How a started service process ended: its exit code or the signal that ended it, as the system
 * reports the exit of main's own child.
 */
export interface ServiceExit {
  readonly code: number | null;
  readonly signal: NodeJS.Signals | null;
}

/** Describe the exit that interrupted a connect or a reconnect. */
export function describeExit(exit: ServiceExit): string {
  if (exit.signal !== null) return signalWords(exit.signal);
  return exit.code === null ? "how it ended is unknown" : `exit code ${String(exit.code)}`;
}

/** A service process main started, whose exit it hears while it runs. */
export interface StartedService {
  /** The process id the operating system gave it. */
  readonly processId: number;
  /** Whether the process has exited. */
  hasExited(): boolean;
  /** Resolves once the process has exited. */
  whenExited(): Promise<ServiceExit>;
}

/**
 * Start the service program detached and resolve once the process exists. Rejects with the
 * operating system's error when it cannot start, an absent program included.
 */
export async function startServiceDetached(
  program: ServiceProgram,
  isolated: IsolatedService | undefined,
): Promise<StartedService> {
  const args = [...program.args];
  if (isolated !== undefined) args.push(ISOLATED_SERVICE_MODE, isolated.home);
  let hasExited = false;
  const exited = Promise.withResolvers<ServiceExit>();
  const processId = await startDetachedProgram(
    program.command,
    args,
    isolated?.environment,
    (code, signal) => {
      hasExited = true;
      exited.resolve({ code, signal });
    },
  );
  return { processId, hasExited: () => hasExited, whenExited: () => exited.promise };
}
