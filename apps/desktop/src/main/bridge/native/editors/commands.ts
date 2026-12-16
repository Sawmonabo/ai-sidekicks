import type { DistributionFile } from "@ai-sidekicks/contracts/repo/folders";
import type { EditorLaunch } from "./installed.js";

/** The argument grammar the editor accepts on Windows and Linux. */
export type EditorCommand = "code" | "zed" | "jetbrains" | "sublime" | "emacs" | "notepad";

/** The native path works in every editor. Remote-capable launchers take the distribution's own path. */
export function editorLaunch(
  command: string,
  kind: EditorCommand,
  targetPath: string,
  line: number | undefined,
  wsl?: DistributionFile,
): EditorLaunch {
  const args: string[] = [];
  let file = targetPath;
  if (wsl !== undefined && (kind === "code" || kind === "zed")) {
    file = wsl.path;
    if (kind === "code") args.push("--remote", `wsl+${wsl.distro}`);
    else args.push("--wsl", `${wsl.user}@${wsl.distro}`);
  }
  if (line !== undefined) {
    switch (kind) {
      case "code":
        args.push("--goto");
        file = `${file}:${line}`;
        break;
      case "zed":
      case "sublime":
        file = `${file}:${line}`;
        break;
      case "jetbrains":
        args.push("--line", String(line));
        break;
      case "emacs":
        args.push(`+${line}`);
        break;
      case "notepad":
        args.push(`-n${line}`);
        break;
    }
  }
  return { command, programArguments: [...args, file], detached: true };
}
