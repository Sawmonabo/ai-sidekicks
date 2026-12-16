// Starting the background service as the person's own process, never the app's child: detached
// into its own session, its standard streams connected to nothing, and the handle released, so
// the service, its runs and its shells keep running when the app quits, is killed, or crashes.
// Main reaches it only through its socket, and ends it only through the client's ending.

import { startDetachedProgram } from "#main/operating-system/detached.js";

import type { ServiceProgram } from "./program.js";

/** Test launch switch that leaves the service lifecycle with the harness. */
export const EXTERNALLY_MANAGED_SERVICE_ENV = "SIDEKICKS_SERVICE_EXTERNALLY_MANAGED";

/** The test harness's private service home. Passed separately from account and shell settings. */
export const ISOLATED_HOME_ENV = "SIDEKICKS_ISOLATED_HOME";

/** The daemon's mode for a temporary home and file-backed credentials. */
export const ISOLATED_SERVICE_MODE = "isolated-service";

/** A missing home on an externally managed test launch must fail private-home validation. */
export function isolatedServiceHome(environment: NodeJS.ProcessEnv): string | undefined {
  if (!__TEST_TIER_BUILD__) {
    return undefined;
  }
  return (
    environment[ISOLATED_HOME_ENV] ??
    (environment[EXTERNALLY_MANAGED_SERVICE_ENV] === "1" ? "" : undefined)
  );
}

/**
 * How a started service process ended: its exit code or the signal that ended it, as the system
 * reports the exit of main's own child.
 */
export interface ServiceExit {
  readonly code: number | null;
  readonly signal: NodeJS.Signals | null;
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
  environment: NodeJS.ProcessEnv,
): Promise<StartedService> {
  const home = isolatedServiceHome(environment);
  const args = [...program.args];
  if (home !== undefined) args.push(ISOLATED_SERVICE_MODE, home);
  let hasExited = false;
  const exited = Promise.withResolvers<ServiceExit>();
  const processId = await startDetachedProgram(
    program.command,
    args,
    environment,
    (code, signal) => {
      hasExited = true;
      exited.resolve({ code, signal });
    },
  );
  return { processId, hasExited: () => hasExited, whenExited: () => exited.promise };
}
