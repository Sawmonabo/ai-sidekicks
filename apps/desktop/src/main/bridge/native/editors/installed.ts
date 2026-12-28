// Which of the catalog's editors this machine has, and how to open a file in one. Both differ by
// operating system, so they sit behind `InstalledEditors`, one form per system, which main's
// operating system module builds. Finding an editor goes through the system's own register of
// installed apps and never through a command path: an app started from the Dock has no command
// path of the person's to search.

import { access, stat } from "node:fs/promises";
import { isMissingPath } from "#main/services/missing-path.js";
import type { DistributionFile } from "@ai-sidekicks/contracts/repo/folders";
import type { EditorEntry } from "#shared/preload-api.js";
import { EDITOR_CATALOG, editorEntriesOf, type EditorDefinition } from "#shared/editor-catalog.js";
import { runProgram, type ProgramRunner } from "./program-runner.js";

/** Where each installed editor lives, by editor id; an editor this machine lacks is absent. */
export type InstalledEditorLocations = ReadonlyMap<string, string>;

/** One program run that opens a file in an editor. */
export interface EditorLaunch {
  /** A desktop application stays open after the handoff. Only its startup is awaited. */
  readonly detached?: true;
  readonly command: string;
  readonly programArguments: readonly string[];
}

/** One operating system's way of finding the catalog's editors and opening a file in one. */
export interface InstalledEditors {
  /** Select a folder action or the system text editor independently of any file extension. */
  defaultLaunch(
    targetPath: string,
    folder: boolean,
    line: number | undefined,
    wsl?: DistributionFile,
  ): Promise<EditorLaunch>;
  /** Which of `editors` this machine has, and where each one's app is. */
  locate(editors: readonly EditorDefinition[]): Promise<InstalledEditorLocations>;
  /** The run that opens `targetPath`, at `line` where one is given, in the editor at `appPath`. */
  launch(
    editor: EditorDefinition,
    appPath: string,
    targetPath: string,
    line: number | undefined,
    wsl: DistributionFile | undefined,
    folder: boolean,
  ): Promise<EditorLaunch>;
}

/** Bind the selected operating system's editor operations to the program runner. */
export type InstalledEditorsFactory = (runProgram: ProgramRunner) => InstalledEditors;

/** Every catalog editor in list order, each saying whether this machine has it. */
export async function listEditors(
  installedEditors: InstalledEditorsFactory,
): Promise<EditorEntry[]> {
  const locations = await installedEditors(runProgram).locate(EDITOR_CATALOG);
  return editorEntriesOf((editorId) => locations.has(editorId));
}

/** Skip missing and non-executable candidates. Other read errors reach the picker. */
export async function firstExisting(
  candidates: readonly string[],
  mode?: number,
): Promise<string | undefined> {
  for (const candidate of candidates) {
    try {
      await access(candidate, mode);
      if ((await stat(candidate)).isFile()) return candidate;
    } catch (failure) {
      if (
        mode !== undefined &&
        failure instanceof Error &&
        "code" in failure &&
        failure.code === "EACCES"
      ) {
        continue;
      }
      if (!isMissingPath(failure)) throw failure;
    }
  }
  return undefined;
}
