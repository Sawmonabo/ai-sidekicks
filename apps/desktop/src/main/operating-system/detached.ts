import { spawn } from "node:child_process";
import path from "node:path";

import type { SupportedPlatform } from "@ai-sidekicks/contracts/platform";

/** What main and the standalone launcher need from the host before starting the daemon. */
export interface DaemonOperatingSystem {
  readonly programName: string;
  readonly isAbsoluteLocalPath: (home: string) => boolean;
  readonly privateServiceEnvironment: (home: string) => Record<string, string>;
}

const POSIX_DAEMON: DaemonOperatingSystem = {
  programName: "sidekicks-daemon",
  isAbsoluteLocalPath: (home) => path.posix.isAbsolute(home),
  privateServiceEnvironment: (home) => ({
    HOME: home,
    TMPDIR: home,
    PATH: "/usr/local/bin:/usr/bin:/bin",
  }),
};

/** The isolated launcher uses the same host operations before Electron is running. */
export const DAEMON_OPERATING_SYSTEMS: Readonly<Record<SupportedPlatform, DaemonOperatingSystem>> =
  {
    darwin: POSIX_DAEMON,
    linux: POSIX_DAEMON,
    win32: {
      programName: "sidekicks-daemon.exe",
      // A rooted path alone can use the current drive or name a network share.
      isAbsoluteLocalPath: (home) => /^[a-z]:[/\\]/i.test(home),
      privateServiceEnvironment,
    },
  };

function privateServiceEnvironment(home: string): Record<string, string> {
  const systemRoot = process.env["SystemRoot"];
  if (!systemRoot) throw new Error("The Windows system folder is unavailable.");
  const system = path.join(systemRoot, "System32");
  return {
    SystemRoot: systemRoot,
    WINDIR: systemRoot,
    ComSpec: path.join(system, "cmd.exe"),
    PATH: [system, systemRoot].join(path.delimiter),
    HOME: home,
    USERPROFILE: home,
    APPDATA: home,
    LOCALAPPDATA: home,
    TEMP: home,
    TMP: home,
  };
}

/** Start a program that can outlive the app. Reject on startup failure and resolve with its pid. */
export function startDetachedProgram(
  command: string,
  args: readonly string[],
  environment: NodeJS.ProcessEnv = process.env,
  onExit?: (code: number | null, signal: NodeJS.Signals | null) => void,
): Promise<number> {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, {
      detached: true,
      windowsHide: true,
      stdio: "ignore",
      env: environment,
    });
    if (onExit !== undefined) child.once("exit", onExit);
    child.once("error", reject);
    child.once("spawn", () => {
      if (child.pid === undefined) {
        reject(new Error(`The program ${command} started with no process id`));
        return;
      }
      // Release only once it exists. Main can still observe its exit while running.
      child.unref();
      resolve(child.pid);
    });
  });
}
