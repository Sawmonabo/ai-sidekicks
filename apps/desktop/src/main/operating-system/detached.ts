import { spawn } from "node:child_process";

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
