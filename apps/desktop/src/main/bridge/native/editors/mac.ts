// The macOS form of the installed editors. Launch Services, asked for every bundle identifier in
// one run of `osascript`, says which editors this machine has; a file opens with `open -a`, or at
// a line through the command the app bundle ships, Xcode's `xed`, or a JetBrains IDE's `--line`.

import path from "node:path";

import * as z from "zod/mini";

import type { DistributionFile } from "@ai-sidekicks/contracts/repo/folders";
import { acceptsLineSuffix, codeArguments, isCodeWorkspace } from "./commands.js";
import { firstExisting } from "./installed.js";
import { EDITOR_CATALOG, type EditorDefinition } from "#shared/editor-catalog.js";
import type { EditorLaunch, InstalledEditorLocations, InstalledEditors } from "./installed.js";
import type { ProgramRunner } from "./program-runner.js";

/**
 * Launch Services answers each requested identifier with the installed app's path.
 * Without an identifier list, ask for the system's plain text handler.
 */
const LAUNCH_SERVICES_LOOKUP_SCRIPT = [
  "function run(argv) {",
  '  ObjC.import("AppKit");',
  "  const found = {};",
  "  if (argv.length === 0) {",
  '    ObjC.import("UniformTypeIdentifiers");',
  "    const url = $.NSWorkspace.sharedWorkspace.URLForApplicationToOpenContentType($.UTTypePlainText);",
  "    if (!url.isNil()) {",
  "      found[ObjC.unwrap($.NSBundle.bundleWithURL(url).bundleIdentifier)] = ObjC.unwrap(url.path);",
  "    }",
  "    return JSON.stringify(found);",
  "  }",
  "  for (const id of JSON.parse(argv[0])) {",
  "    const url = $.NSWorkspace.sharedWorkspace.URLForApplicationWithBundleIdentifier(id);",
  "    if (!url.isNil()) { found[id] = ObjC.unwrap(url.path); }",
  "  }",
  "  return JSON.stringify(found);",
  "}",
].join("\n");

const appPathsByBundleIdSchema = z.record(z.string(), z.string());

// Finder can display package folders in their parent without running an app inside them.
const OPEN_FOLDER_SCRIPT = [
  "function run(argv) {",
  '  ObjC.import("AppKit");',
  "  const workspace = $.NSWorkspace.sharedWorkspace;",
  "  const bundle = workspace.isFilePackageAtPath(argv[0]);",
  '  if (!workspace.selectFileInFileViewerRootedAtPath(bundle ? argv[0] : null, bundle ? "" : argv[0])) {',
  '    throw Error("Finder could not show the folder.");',
  "  }",
  "}",
].join("\n");

/** The macOS launcher that opens a file with a named app. */
const OPEN_COMMAND = "/usr/bin/open";

/**
 * Xcode's own command inside the found app, which takes a line. Not `/usr/bin/xed`: that asks
 * `xcrun`, which finds no `xed` while only the Command Line Tools are selected.
 */
const XED_IN_APP = "Contents/Developer/usr/bin/xed";

/** The macOS form: Launch Services through `osascript`, and the system's own launchers. */
export class MacInstalledEditors implements InstalledEditors {
  readonly #runProgram: ProgramRunner;

  public constructor(runProgram: ProgramRunner) {
    this.#runProgram = runProgram;
  }

  /** Throws when `osascript` fails or answers anything but bundle ids mapped to app paths. */
  public async locate(editors: readonly EditorDefinition[]): Promise<InstalledEditorLocations> {
    return this.#lookup(
      editors.flatMap((editor) => editor.macBundleIds),
      editors,
    );
  }

  /** Open directories in Finder, revealing bundles. Files always use the text editor. */
  public async defaultLaunch(
    targetPath: string,
    folder: boolean,
    line: number | undefined,
  ): Promise<EditorLaunch> {
    if (folder) {
      return {
        command: "/usr/bin/osascript",
        programArguments: ["-l", "JavaScript", "-e", OPEN_FOLDER_SCRIPT, targetPath],
      };
    }
    if (isCodeWorkspace(targetPath) || line !== undefined) {
      const locations = await this.#lookup(undefined, EDITOR_CATALOG);
      for (const editor of EDITOR_CATALOG) {
        const appPath = locations.get(editor.id);
        if (appPath) return this.launch(editor, appPath, targetPath, line);
      }
    }
    return { command: OPEN_COMMAND, programArguments: ["-t", targetPath] };
  }

  /** Prefer a document handoff unless a line or the workspace extension needs a command. */
  public async launch(
    editor: EditorDefinition,
    appPath: string,
    targetPath: string,
    line: number | undefined,
    _wsl?: DistributionFile,
    folder = false,
  ): Promise<EditorLaunch> {
    const plainOpen = { command: OPEN_COMMAND, programArguments: ["-a", appPath, targetPath] };
    const launch = editor.macLineLaunch;
    if (folder || !launch) return plainOpen;
    if (launch.kind === "bundledCommand") {
      const needsFileUri = launch.lineForm === "goto" && isCodeWorkspace(targetPath);
      if (line === undefined && !needsFileUri) return plainOpen;
      const command = await firstExisting(
        launch.relativePaths.map((relativePath) => path.join(appPath, relativePath)),
      );
      if (!command) {
        if (needsFileUri)
          throw new Error("The editor has no command to open this document as text.");
        return plainOpen;
      }
      if (launch.lineForm === "goto") {
        return { command, programArguments: codeArguments(targetPath, false, line) };
      }
      if (line === undefined || !(await acceptsLineSuffix(targetPath, line))) return plainOpen;
      return { command, programArguments: [`${targetPath}:${String(line)}`] };
    }
    if (line === undefined) return plainOpen;
    if (launch.kind === "xed") {
      const command = await firstExisting([path.join(appPath, XED_IN_APP)]);
      return command === undefined
        ? plainOpen
        : { command, programArguments: ["--line", String(line), targetPath] };
    }
    return {
      command: OPEN_COMMAND,
      programArguments: ["-na", appPath, "--args", "--line", String(line), targetPath],
    };
  }

  async #lookup(
    bundleIds: readonly string[] | undefined,
    editors: readonly EditorDefinition[],
  ): Promise<InstalledEditorLocations> {
    const printed = await this.#runProgram("/usr/bin/osascript", [
      "-l",
      "JavaScript",
      "-e",
      LAUNCH_SERVICES_LOOKUP_SCRIPT,
      ...(bundleIds === undefined ? [] : [JSON.stringify(bundleIds)]),
    ]);
    const appPathsByBundleId = appPathsByBundleIdSchema.parse(JSON.parse(printed));
    const locations = new Map<string, string>();
    for (const editor of editors) {
      const appPath = editor.macBundleIds
        .map((bundleId) => appPathsByBundleId[bundleId])
        .find((found) => found !== undefined);
      if (appPath !== undefined) {
        locations.set(editor.id, appPath);
      }
    }
    return locations;
  }
}
