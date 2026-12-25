import { lstat } from "node:fs/promises";
import path from "node:path";
import { pathToFileURL } from "node:url";
import type { DistributionFile } from "@ai-sidekicks/contracts/repo/folders";
import { isMissingPath } from "#main/services/missing-path.js";
import type { EditorLaunch } from "./installed.js";

/** The argument grammar the editor accepts on Windows and Linux. */
export type EditorCommand = "code" | "zed" | "jetbrains" | "sublime" | "emacs" | "notepad";

/** The native path works in every editor. Remote-capable launchers take the distribution's own path. */
export async function editorLaunch(
  command: string,
  kind: EditorCommand,
  targetPath: string,
  folder: boolean,
  line: number | undefined,
  wsl?: DistributionFile,
): Promise<EditorLaunch> {
  const args: string[] = [];
  let file = targetPath;
  if (kind === "code") {
    const programArguments = codeArguments(targetPath, folder, line, wsl);
    return { command, programArguments, detached: true };
  }
  // The WSL launcher parses a position before looking at the file, then decodes a file URL.
  // Use the checked Windows name if that would trim or reinterpret the literal Linux name.
  if (kind === "zed" && wsl && unambiguousGuestPath(wsl)) {
    file = wsl.path;
    args.push("--wsl", `${wsl.user}@${wsl.distro}`);
  }
  if (kind === "sublime" && /:[0-9]+$/u.test(file)) {
    throw new Error("This editor treats the end of the filename as a line number.");
  }
  if (!folder && line !== undefined) {
    switch (kind) {
      case "zed":
      case "sublime":
        if (file !== targetPath || (await acceptsLineSuffix(file, line))) file = `${file}:${line}`;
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

/** Preserve a literal name when a numeric field could be parsed as a line or column. */
export function codeArguments(
  targetPath: string,
  folder: boolean,
  line: number | undefined,
  wsl?: DistributionFile,
): string[] {
  const file = wsl?.path ?? targetPath;
  const atLine = !folder && line !== undefined && !hasNumericField(file);
  const args = atLine ? ["--goto"] : [];
  let name = file;
  // A remote path alone guesses the file type from its extension. An explicit URI also
  // preserves whitespace and treats a workspace document as text instead of opening it.
  if (wsl || file.trimEnd() !== file || isCodeWorkspace(file)) {
    args.push(folder ? "--folder-uri" : "--file-uri");
    name = wsl
      ? `vscode-remote://wsl+${encodeURIComponent(wsl.distro)}${file.split("/").map(encodeURIComponent).join("/")}`
      : pathToFileURL(file).href;
    name = name.replace(/\.(code-workspace)$/iu, "%2E$1");
  }
  args.push(atLine ? `${name}:${line}` : name);
  return args;
}

/** A bare path with this extension opens a workspace instead of the document. */
export function isCodeWorkspace(file: string): boolean {
  return /\.code-workspace$/iu.test(file);
}

/** Some editors prefer a real sibling named `file:7` to line 7 of `file`. */
export async function acceptsLineSuffix(file: string, line: number): Promise<boolean> {
  if (path.basename(file).includes(":") || file.trimEnd() !== file) return false;
  try {
    await lstat(`${file}:${line}`);
    return false;
  } catch (failure) {
    if (isMissingPath(failure)) return true;
    // An extra suffix can exceed the name limit even for a valid file.
    if (failure instanceof Error && "code" in failure && failure.code === "ENAMETOOLONG") {
      return false;
    }
    throw failure;
  }
}

function hasNumericField(file: string): boolean {
  return file.split(":").some((field) => !Number.isNaN(Number(field)));
}

function unambiguousGuestPath(wsl: DistributionFile): boolean {
  return (
    wsl.path.trimEnd() === wsl.path &&
    !/[:()%]/u.test(wsl.path) &&
    !wsl.user.startsWith("-") &&
    !wsl.user.includes("@")
  );
}
