// The Rust background service runs on a private home and endpoint before Electron starts.
// Its isolated mode uses file-backed credentials and skips the account's login shell.

import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync } from "node:fs";
import path from "node:path";

import { DAEMON_READY_LINE } from "@ai-sidekicks/contracts/daemon/lifecycle";
import { onTestFinished } from "vitest";

import { resolveDevelopmentServiceProgram } from "#main/services/daemon/service/program.js";
import { EXTERNALLY_MANAGED_SERVICE_ENV } from "#main/services/daemon/service/start.js";
import { describeFailure } from "#shared/failure-message.js";
import { spawnManagedChild } from "./electron/child/spawner.js";
import { MAIN_ENTRY_PATH } from "./fixture/bundle.js";
import { SPAWNED_TREE_HOST_QUERY_CEILING_MS } from "./process-tree/budget.js";

/** The daemon's mode for a temporary home and file-backed credentials. */
const ISOLATED_SERVICE_MODE = "isolated-service";

/** Bound startup diagnostics in case the daemon logs continuously before becoming ready. */
const STARTUP_LOG_TAIL_LENGTH = 16_384;

/** How long the smoke harness waits for the daemon before launching Electron, in milliseconds. */
const ISOLATED_SERVICE_READY_TIMEOUT_MS = 10_000;

/**
 * What a service start can spend before its launch begins, for an enclosing test budget: the
 * spawn's blocking host queries, which no ready wait contains, then the ready wait.
 */
export const ISOLATED_SERVICE_START_CEILING_MS: number =
  SPAWNED_TREE_HOST_QUERY_CEILING_MS + ISOLATED_SERVICE_READY_TIMEOUT_MS;

/** The environment a launch runs under so its service is the isolated one. */
export interface IsolatedService {
  readonly environment: Readonly<Record<string, string>>;
}

/** A spawn harness's service start: the environment its launch runs under, or why it failed. */
export type SpawnHarnessService = IsolatedService | { readonly failure: string };

/**
 * Starts a service in a fresh home and run folder and resolves once it answers, within
 * `readyWithinMs`. Must run inside a test: the service is killed and its folders removed when the
 * test settles. Throws when the service is not built, exits, or is not ready in time, and fails
 * the test when the service exits before the test settles.
 */
export async function startIsolatedService(readyWithinMs: number): Promise<IsolatedService> {
  if (process.platform === "win32") {
    throw new Error("The desktop test harness starts an isolated service only on macOS and Linux.");
  }

  const { command, args } = resolveDevelopmentServiceProgram(path.dirname(MAIN_ENTRY_PATH));
  if (!existsSync(command)) {
    throw new Error(
      `The background service is not built (${command}). Run ` +
        "pnpm turbo run build --filter=sidekicks-daemon.",
    );
  }

  // Darwin places its sockets under HOME and limits the full path to 104 bytes.
  const root = mkdtempSync(path.join(realpathSync("/tmp"), "aisk-"));
  const homeDirectory = path.join(root, "home");
  const runtimeDirectory = path.join(homeDirectory, "run");
  // The Linux client discovers the fixture endpoint through its ordinary runtime directory.
  const environment = { HOME: homeDirectory, XDG_RUNTIME_DIR: runtimeDirectory };
  const removeRoot = (): void => rmSync(root, { recursive: true, force: true });
  try {
    mkdirSync(homeDirectory, { mode: 0o700 });
    mkdirSync(runtimeDirectory, { mode: 0o700 });
  } catch (failure) {
    removeRoot();
    throw failure;
  }

  const managed = spawnManagedChild({
    command,
    args: [...args, ISOLATED_SERVICE_MODE, homeDirectory],
    cwd: root,
    // The daemon passes its environment to providers. Keep account credentials and tool
    // configuration out while leaving system tools such as Git available.
    env: { HOME: homeDirectory, PATH: "/usr/bin:/bin", TMPDIR: root },
    releaseAfterTermination: removeRoot,
  });

  const ready = Promise.withResolvers<void>();
  let startupOutput = "";
  let isReady = false;
  let exitAfterReady: string | undefined;
  const timer = setTimeout(() => {
    ready.reject(
      new Error(
        `The isolated service was not ready within ${String(readyWithinMs)} ms: ${startupOutput}`,
      ),
    );
  }, readyWithinMs);
  managed.child.stdout.resume();
  managed.child.stderr.on("data", (chunk: Buffer) => {
    if (isReady) {
      return;
    }
    const output = startupOutput + chunk.toString("utf8");
    startupOutput = output.slice(-STARTUP_LOG_TAIL_LENGTH);
    if (output.includes(DAEMON_READY_LINE)) {
      isReady = true;
      ready.resolve();
    }
  });
  managed.child.once("error", (failure) => {
    if (isReady) {
      exitAfterReady = describeFailure(failure);
      return;
    }
    ready.reject(failure);
  });
  managed.child.once("close", (code, signal) => {
    const exit = `code ${String(code)}, signal ${String(signal)}`;
    if (isReady) {
      exitAfterReady = exit;
      return;
    }
    ready.reject(
      new Error(`The isolated service exited before it was ready (${exit}): ${startupOutput}`),
    );
  });
  try {
    await ready.promise;
  } finally {
    clearTimeout(timer);
  }

  // Registered after the spawner's teardown, so it runs first and the teardown's own kill is
  // never read as the service dying.
  onTestFinished(() => {
    if (exitAfterReady !== undefined) {
      throw new Error(`The isolated service exited while the test was running (${exitAfterReady})`);
    }
  });
  return { environment: { ...environment, [EXTERNALLY_MANAGED_SERVICE_ENV]: "1" } };
}

/**
 * Starts the service for a spawn harness's launch and gives Electron its private endpoint. The
 * harness reports a failed start as its own result.
 */
export async function startSpawnHarnessService(): Promise<SpawnHarnessService> {
  try {
    return await startIsolatedService(ISOLATED_SERVICE_READY_TIMEOUT_MS);
  } catch (serviceFailure: unknown) {
    return { failure: describeFailure(serviceFailure) };
  }
}
