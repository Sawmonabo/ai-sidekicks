import path from "node:path";
import * as z from "zod/mini";
import type { DistributionFile } from "@ai-sidekicks/contracts/repo/folders";
import type { EditorDefinition } from "#shared/editor-catalog.js";
import { editorLaunch, type EditorCommand } from "./commands.js";
import { firstExisting } from "./installed.js";
import type { EditorLaunch, InstalledEditorLocations, InstalledEditors } from "./installed.js";
import type { ProgramRunner } from "./program-runner.js";

interface WindowsEditor {
  readonly kind: EditorCommand;
  readonly executables: readonly string[];
}

const WINDOWS_EDITORS: Readonly<Record<string, WindowsEditor>> = {
  vscode: { kind: "code", executables: ["Code.exe"] },
  "vscode-insiders": { kind: "code", executables: ["Code - Insiders.exe"] },
  cursor: { kind: "code", executables: ["Cursor.exe"] },
  "devin-desktop": { kind: "code", executables: ["Devin Desktop.exe", "Windsurf.exe"] },
  vscodium: { kind: "code", executables: ["VSCodium.exe"] },
  "sublime-text": { kind: "sublime", executables: ["sublime_text.exe"] },
  zed: { kind: "zed", executables: ["zed.exe"] },
  "intellij-idea": { kind: "jetbrains", executables: ["idea64.exe"] },
  webstorm: { kind: "jetbrains", executables: ["webstorm64.exe"] },
  pycharm: { kind: "jetbrains", executables: ["pycharm64.exe"] },
  goland: { kind: "jetbrains", executables: ["goland64.exe"] },
  clion: { kind: "jetbrains", executables: ["clion64.exe"] },
  rubymine: { kind: "jetbrains", executables: ["rubymine64.exe"] },
  phpstorm: { kind: "jetbrains", executables: ["phpstorm64.exe"] },
  rider: { kind: "jetbrains", executables: ["rider64.exe"] },
  rustrover: { kind: "jetbrains", executables: ["rustrover64.exe"] },
  emacs: { kind: "emacs", executables: ["runemacs.exe", "emacs.exe"] },
  "notepad-plus-plus": { kind: "notepad", executables: ["notepad++.exe"] },
};

// One local registry read. No file, distribution, editor argument or other user input is script.
const READ_APPLICATIONS = String.raw`
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$roots = @('HKCU:\Software', 'HKLM:\Software', 'HKLM:\Software\WOW6432Node')
$apps = @{}
$wanted = '${Object.values(WINDOWS_EDITORS)
  .flatMap((editor) => editor.executables)
  .join("|")}'.Split('|')
function Add-Editor([string] $candidate) {
 if ([string]::IsNullOrWhiteSpace($candidate)) { return }
 $file = [Environment]::ExpandEnvironmentVariables(($candidate -replace ',\s*-?\d+$','').Trim().Trim('"'))
 if ($file -notlike '*.exe' -or $file.IndexOfAny([IO.Path]::GetInvalidPathChars()) -ge 0) { return }
 $name = [IO.Path]::GetFileName($file)
 if ($wanted -contains $name -and -not $apps.ContainsKey($name) -and [IO.Path]::IsPathRooted($file) -and [IO.File]::Exists($file)) {
   $apps[$name] = $file
 }
}
foreach ($root in $roots) {
 $current = "$root\Microsoft\Windows\CurrentVersion"
 $paths = "$current\App Paths"
 if (Test-Path -LiteralPath $paths) {
  foreach ($entry in Get-ChildItem -LiteralPath $paths) {
   if ($wanted -contains $entry.PSChildName) { Add-Editor $entry.GetValue('') }
  }
 }
 $uninstall = "$current\Uninstall"
 if (Test-Path -LiteralPath $uninstall) {
  foreach ($entry in Get-ChildItem -LiteralPath $uninstall) {
   Add-Editor $entry.GetValue('DisplayIcon')
  }
 }
}
ConvertTo-Json -InputObject $apps -Compress
`;

const applicationPaths = z.record(z.string(), z.string());

// Ask Windows for the executable associated with .txt. Never evaluate a shell command template
// or put a file name from a session into this script. Packaged apps can lack a direct launcher.
const READ_TEXT_EDITOR = String.raw`
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Add-Type -Namespace Desktop -Name TextEditor -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("shlwapi.dll", CharSet=System.Runtime.InteropServices.CharSet.Unicode)]
public static extern int AssocQueryString(uint flags, uint query, string extension,
    string verb, System.Text.StringBuilder output, ref uint length);
'@
[uint32] $length = 32768
$buffer = [Text.StringBuilder]::new($length)
# ASSOCSTR_EXECUTABLE returns just the executable, without arguments.
if ([Desktop.TextEditor]::AssocQueryString(0, 2, '.txt', 'open', $buffer, [ref]$length) -eq 0) {
  $program = $buffer.ToString()
  if ([IO.File]::Exists($program)) { $program }
}
`;

function systemDirectory(): string {
  const root = process.env["SystemRoot"];
  if (!root || !path.win32.isAbsolute(root)) {
    throw new Error("The Windows system folder is unavailable.");
  }
  return path.win32.join(root, "System32");
}

/** Locate editors in the current user's and machine's application registers, in that order. */
export class WindowsInstalledEditors implements InstalledEditors {
  readonly #run: ProgramRunner;
  public constructor(run: ProgramRunner) {
    this.#run = run;
  }

  /** Run the fixed lookup once per list or open. */
  public async locate(editors: readonly EditorDefinition[]): Promise<InstalledEditorLocations> {
    const printed = await this.#query(READ_APPLICATIONS);
    const byName = new Map(
      Object.entries(applicationPaths.parse(JSON.parse(printed))).map(([name, file]) => [
        name.toLowerCase(),
        file,
      ]),
    );
    const locations = new Map<string, string>();
    for (const editor of editors) {
      for (const name of WINDOWS_EDITORS[editor.id]?.executables ?? []) {
        const file = byName.get(name.toLowerCase());
        if (
          file !== undefined &&
          path.win32.isAbsolute(file) &&
          path.win32.basename(file).toLowerCase() === name.toLowerCase()
        ) {
          locations.set(editor.id, file);
          break;
        }
      }
    }
    return locations;
  }

  /** Use the system text editor when its launcher takes a file, otherwise Windows Notepad. */
  public async defaultLaunch(
    targetPath: string,
    folder: boolean,
    line: number | undefined,
    wsl?: DistributionFile,
  ): Promise<EditorLaunch> {
    if (folder) {
      return {
        command: path.win32.resolve(systemDirectory(), "..", "explorer.exe"),
        programArguments: [targetPath.endsWith("\\") ? targetPath : targetPath + "\\"],
        detached: true,
      };
    }
    const associated = (await this.#query(READ_TEXT_EDITOR)).trim();
    const executable = path.win32.basename(associated).toLowerCase();
    const editor = Object.values(WINDOWS_EDITORS).find((entry) =>
      entry.executables.some((name) => name.toLowerCase() === executable),
    );
    if (editor && path.win32.isAbsolute(associated)) {
      return this.#command(associated, editor.kind, targetPath, folder, line, wsl);
    }
    return {
      command: path.win32.join(systemDirectory(), "notepad.exe"),
      programArguments: [targetPath],
      detached: true,
    };
  }

  /** Start the registered application, never a command shim or shell. */
  public async launch(
    editor: EditorDefinition,
    appPath: string,
    targetPath: string,
    line: number | undefined,
    wsl: DistributionFile | undefined,
    folder: boolean,
  ): Promise<EditorLaunch> {
    const program = WINDOWS_EDITORS[editor.id];
    if (!program) throw new Error("The editor is unavailable on Windows.");
    return this.#command(appPath, program.kind, targetPath, folder, line, wsl);
  }

  async #command(
    appPath: string,
    kind: EditorCommand,
    targetPath: string,
    folder: boolean,
    line: number | undefined,
    wsl?: DistributionFile,
  ): Promise<EditorLaunch> {
    if (kind === "zed" && wsl) {
      // The registered GUI executable opens native paths. Only the CLI accepts --wsl.
      const command = await firstExisting([
        path.win32.join(path.win32.dirname(appPath), "bin", "zed.exe"),
      ]);
      if (command) return editorLaunch(command, kind, targetPath, folder, line, wsl);
      return editorLaunch(appPath, kind, targetPath, folder, line);
    }
    return editorLaunch(appPath, kind, targetPath, folder, line, wsl);
  }

  #query(script: string): Promise<string> {
    return this.#run(
      path.win32.join(systemDirectory(), "WindowsPowerShell", "v1.0", "powershell.exe"),
      ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script],
    );
  }
}
