import { constants } from "node:fs";
import { open, opendir } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";

import { parse } from "ini";
import * as z from "zod/mini";

import { isMissingPath } from "#main/services/missing-path.js";
import type { DistributionFile } from "@ai-sidekicks/contracts/repo/folders";
import { EDITOR_CATALOG, type EditorDefinition } from "#shared/editor-catalog.js";
import { editorLaunch, type EditorCommand } from "./commands.js";
import { firstExisting } from "./installed.js";
import type { EditorLaunch, InstalledEditorLocations, InstalledEditors } from "./installed.js";
import type { ProgramRunner } from "./program-runner.js";

interface LinuxEditor {
  readonly kind: EditorCommand;
  readonly ids: readonly string[];
  readonly programs: readonly string[];
  readonly launchers?: readonly string[];
}

function jetbrains(program: string, application: string): LinuxEditor {
  return {
    kind: "jetbrains",
    ids: [
      `jetbrains-${program}`,
      `jetbrains-${program}-ce`,
      `com.jetbrains.${application}`,
      `com.jetbrains.${application}-Community`,
    ],
    programs: [program, `${program}.sh`],
    launchers: [`/opt/${application}/bin/${program}.sh`],
  };
}

const LINUX_EDITORS: Readonly<Record<string, LinuxEditor>> = {
  vscode: {
    kind: "code",
    ids: ["code", "code-oss", "code_code", "com.visualstudio.code"],
    programs: ["code", "code-oss"],
    launchers: ["/usr/share/code/bin/code"],
  },
  "vscode-insiders": {
    kind: "code",
    ids: ["code-insiders", "code-insiders_code-insiders", "com.visualstudio.code.insiders"],
    programs: ["code-insiders"],
    launchers: ["/usr/share/code-insiders/bin/code-insiders"],
  },
  cursor: {
    kind: "code",
    ids: ["cursor", "com.cursor.Cursor"],
    programs: ["cursor", "Cursor.AppImage"],
    launchers: ["/opt/Cursor/cursor"],
  },
  "devin-desktop": {
    kind: "code",
    ids: ["devin-desktop", "windsurf"],
    programs: ["devin-desktop", "windsurf"],
    launchers: ["/usr/share/devin-desktop/bin/devin-desktop", "/usr/share/windsurf/bin/windsurf"],
  },
  vscodium: {
    kind: "code",
    ids: ["codium", "vscodium", "com.vscodium.codium"],
    programs: ["codium", "vscodium"],
    launchers: ["/usr/share/codium/bin/codium"],
  },
  "sublime-text": {
    kind: "sublime",
    ids: ["sublime_text", "sublime-text", "com.sublimetext.three"],
    programs: ["sublime_text", "subl"],
    launchers: ["/opt/sublime_text/sublime_text"],
  },
  zed: {
    kind: "zed",
    ids: ["zed", "dev.zed.Zed"],
    programs: ["zed", "zeditor"],
    launchers: [path.join(homedir(), ".local", "zed.app", "bin", "zed")],
  },
  "intellij-idea": jetbrains("idea", "IntelliJ-IDEA"),
  webstorm: jetbrains("webstorm", "WebStorm"),
  pycharm: jetbrains("pycharm", "PyCharm"),
  goland: jetbrains("goland", "GoLand"),
  clion: jetbrains("clion", "CLion"),
  rubymine: jetbrains("rubymine", "RubyMine"),
  phpstorm: jetbrains("phpstorm", "PhpStorm"),
  rider: jetbrains("rider", "Rider"),
  rustrover: jetbrains("rustrover", "RustRover"),
  emacs: { kind: "emacs", ids: ["emacs", "org.gnu.Emacs"], programs: ["emacs", "emacsclient"] },
};

const desktopEntry = z.object({
  "Desktop Entry": z.object({
    Type: z.literal("Application"),
    Exec: z.string(),
    StartupWMClass: z.optional(z.string()),
    NoDisplay: z.optional(z.boolean()),
    Terminal: z.optional(z.boolean()),
    Hidden: z.optional(z.boolean()),
  }),
});

interface Application {
  readonly id: string;
  readonly file: string;
  readonly program: string;
  readonly windowClass: string | undefined;
  readonly isSecondary: boolean;
}

function applicationFolders(): readonly string[] {
  const dataHome = process.env["XDG_DATA_HOME"] || path.join(homedir(), ".local", "share");
  const directories = process.env["XDG_DATA_DIRS"] || "/usr/local/share:/usr/share";
  return Array.from(
    new Set([dataHome, ...directories.split(":")].filter((folder) => path.isAbsolute(folder))),
    (folder) => path.join(folder, "applications"),
  );
}

async function readApplication(file: string, id: string): Promise<Application | undefined> {
  const entry = await open(file, constants.O_RDONLY | constants.O_NONBLOCK);
  try {
    const info = await entry.stat();
    if (!info.isFile() || info.size > 1024 * 1024) return undefined;
    const parsed: unknown = parse(await entry.readFile({ encoding: "utf8" }));
    const reading = desktopEntry.safeParse(parsed);
    if (!reading.success) return undefined;
    const fields = reading.data["Desktop Entry"];
    if (fields.Hidden) return undefined;
    // Only an executable can match. Arguments, field codes and shell expressions are never run.
    const match = /^(?:"([^"]+)"|([^\s"]+))(?:\s|$)/u.exec(fields.Exec);
    const program = match?.[1] ?? match?.[2];
    if (program === undefined) return undefined;
    return {
      id,
      file,
      program,
      windowClass: fields.StartupWMClass,
      isSecondary: fields.Terminal === true || fields.NoDisplay === true,
    };
  } finally {
    await entry.close();
  }
}

async function applications(): Promise<Application[]> {
  const entries: Application[] = [];
  const seen = new Set<string>();
  for (const directory of applicationFolders()) {
    try {
      const folder = await opendir(directory, { recursive: true });
      for await (const item of folder) {
        if (!item.name.endsWith(".desktop") || !(item.isFile() || item.isSymbolicLink())) continue;
        const file = path.join(item.parentPath, item.name);
        const id = path.relative(directory, file).slice(0, -".desktop".length).replaceAll("/", "-");
        if (seen.has(id)) continue;
        seen.add(id);
        try {
          const app = await readApplication(file, id);
          if (app) entries.push(app);
        } catch (error) {
          // Desktop entries may be links left by an uninstalled application.
          if (!isMissingPath(error)) throw error;
        }
      }
    } catch (error) {
      if (!isMissingPath(error)) throw error;
    }
  }
  return entries;
}

function score(editor: LinuxEditor, entry: Application): number {
  const weight = entry.isSecondary ? 0 : 3;
  if (editor.ids.includes(entry.id)) return weight + 3;
  if (
    editor.kind === "jetbrains" &&
    entry.windowClass !== undefined &&
    editor.ids.includes(entry.windowClass)
  )
    return weight + 2;
  return editor.programs.includes(path.basename(entry.program)) ? weight + 1 : 0;
}

function knownLaunchers(editor: LinuxEditor): readonly string[] {
  const folders = [
    path.join(homedir(), ".local", "bin"),
    path.join(homedir(), ".local", "share", "JetBrains", "Toolbox", "scripts"),
    "/usr/local/bin",
    "/usr/bin",
    "/snap/bin",
  ];
  return [
    ...(editor.launchers ?? []),
    ...folders.flatMap((folder) => editor.programs.map((program) => path.join(folder, program))),
  ];
}

/** Read the installed applications in XDG precedence order, with vendor launchers as a fallback. */
export class LinuxInstalledEditors implements InstalledEditors {
  readonly #flatpakIds = new Map<string, string>();
  readonly #run: ProgramRunner;

  public constructor(run: ProgramRunner) {
    this.#run = run;
  }

  /** Choose the registered folder manager or plain text application independent of extension. */
  public async defaultLaunch(
    targetPath: string,
    folder: boolean,
    line: number | undefined,
  ): Promise<EditorLaunch> {
    const mime = folder ? "inode/directory" : "text/plain";
    const id = (await this.#run("/usr/bin/xdg-mime", ["query", "default", mime])).trim();
    const application = (await applications()).find((entry) => `${entry.id}.desktop` === id);
    if (!application) throw new Error("The system has no default application for this item.");
    // Known editors use the same path and line grammar even when chosen by the system.
    const match = EDITOR_CATALOG.map((editor) => {
      const definition = LINUX_EDITORS[editor.id];
      return { editor, score: definition ? score(definition, application) : 0 };
    }).sort((a, b) => b.score - a.score)[0];
    if (match && match.score > 0) {
      const { editor } = match;
      const locations = await this.#locations([editor], [application]);
      const command = locations.get(editor.id);
      if (!command) throw new Error("The registered editor is not available.");
      return this.launch(editor, command, targetPath, line, undefined, folder);
    }
    // GIO expands the registered entry's field codes. Only the known application entry is
    // launched. Even when targetPath itself ends in .desktop it is a separate document argument.
    return { command: "/usr/bin/gio", programArguments: ["launch", application.file, targetPath] };
  }

  /** An application's desktop id wins over another application's matching executable. */
  public async locate(editors: readonly EditorDefinition[]): Promise<InstalledEditorLocations> {
    return this.#locations(editors, await applications());
  }

  /** Open the known launcher directly, supplying only the app's arguments. */
  public async launch(
    editor: EditorDefinition,
    appPath: string,
    targetPath: string,
    line: number | undefined,
    wsl: DistributionFile | undefined,
    folder: boolean,
  ): Promise<EditorLaunch> {
    const definition = LINUX_EDITORS[editor.id];
    if (!definition) throw new Error("The editor is unavailable on Linux.");
    const launch = await editorLaunch(appPath, definition.kind, targetPath, folder, line, wsl);
    const application = this.#flatpakIds.get(editor.id);
    return application === undefined
      ? launch
      : { ...launch, programArguments: ["run", application, ...launch.programArguments] };
  }

  async #locations(
    editors: readonly EditorDefinition[],
    entries: readonly Application[],
  ): Promise<InstalledEditorLocations> {
    const locations = new Map<string, string>();
    this.#flatpakIds.clear();
    await Promise.all(
      editors.map(async (editor) => {
        const definition = LINUX_EDITORS[editor.id];
        if (!definition) return;
        const found = entries
          .map((entry) => ({ entry, score: score(definition, entry) }))
          .filter((match) => match.score > 0)
          .sort((a, b) => b.score - a.score);
        for (const { entry } of found) {
          if (
            path.basename(entry.program) === "flatpak" &&
            definition.ids.includes(entry.id) &&
            entry.id.split(".").length >= 3
          ) {
            const flatpak = await firstExisting(
              ["/usr/bin/flatpak", "/usr/local/bin/flatpak"],
              constants.X_OK,
            );
            if (flatpak) {
              this.#flatpakIds.set(editor.id, entry.id);
              locations.set(editor.id, flatpak);
              return;
            }
          }
          if (
            !path.isAbsolute(entry.program) ||
            !definition.programs.includes(path.basename(entry.program))
          )
            continue;
          const candidate = await firstExisting([entry.program], constants.X_OK);
          if (candidate) {
            locations.set(editor.id, candidate);
            return;
          }
        }
        const launcher = await firstExisting(knownLaunchers(definition), constants.X_OK);
        if (launcher) locations.set(editor.id, launcher);
      }),
    );
    return locations;
  }
}
