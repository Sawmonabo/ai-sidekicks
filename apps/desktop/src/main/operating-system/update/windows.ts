import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { realpath } from "node:fs/promises";
import { createRequire } from "node:module";
import path from "node:path";
import { promisify } from "node:util";
import { app } from "electron";
import { APP_BUNDLE_IDENTIFIER, APP_DISPLAY_NAME } from "@ai-sidekicks/contracts/app-identity";
import type { InstallRecovery, RelaunchInstaller } from "../contract.js";
import { DAEMON_OPERATING_SYSTEMS } from "../detached.js";
import {
  checkArtifact,
  checkRetainedArtifact,
  discardArtifact,
  installFingerprint,
  keepArtifact,
  packagedFeed,
  releaseDigests,
} from "./artifact.js";

const LOCAL_APP_DATA = 0x1c;
const SYSTEM = 0x25;

// The stock verifier accepts an unavailable PowerShell on some systems.
// Require positive publisher and per-user installation evidence. Paths and
// names are data, never part of the script or read from an uninstall command.
const VERIFY_INSTALLER = String.raw`
$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { exit 1 }
$root = [Microsoft.Win32.Registry]::CurrentUser
$item = $root.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Uninstall\' + $env:INSTALL_KEY)
$install = $root.OpenSubKey('Software\' + $env:INSTALL_KEY)
if (!$item -or !$install -or
    $install.GetValue('InstallLocation') -ne [IO.Path]::GetDirectoryName($env:APP_EXE) -or
    $item.GetValue('DisplayIcon') -ne ($env:APP_EXE + ',0') -or
    $item.GetValue('DisplayVersion') -cne $env:APP_VERSION -or
    $item.GetValue('UninstallString') -notlike '*" /currentuser') { exit 1 }
$publishers = ConvertFrom-Json -InputObject $env:PUBLISHERS
foreach ($file in @($env:PREVIOUS, $env:CURRENT)) {
  $signature = Get-AuthenticodeSignature -LiteralPath $file
  $certificate = $signature.SignerCertificate
  if ($signature.Status -ne 'Valid' -or !$certificate -or $signature.Path -ne $file) { exit 1 }
  if ($publishers -cnotcontains $certificate.Subject -and
      $publishers -cnotcontains $certificate.GetNameInfo('SimpleName', $false)) { exit 1 }
}
[Console]::Write('verified')
`;

/** NSIS stores the complete per-user installer until the replacement installs. */
export const windowsInstallRecovery: InstallRecovery = {
  destination: installedExecutable,

  async keepPreviousInstall(copyId, staged) {
    const version = app.getVersion();
    const feed = await packagedFeed();
    const cache = path.join(knownFolder(LOCAL_APP_DATA), feed.updaterCacheDirName);
    if (
      path.extname(staged.downloadedFile).toLowerCase() !== ".exe" ||
      path.relative(path.join(cache, "pending"), path.dirname(staged.downloadedFile)) !== ""
    )
      throw new Error("The download is outside the installed updater's cache.");
    const { previous, next } = await releaseDigests(feed, "exe", version, staged);
    const copy = retainedInstaller(copyId);
    const checkNext = await checkArtifact(staged.downloadedFile, next);
    const checkPrevious = await keepArtifact(path.join(cache, "installer.exe"), copy, previous);
    const target = await verifyInstall(feed.publisherName, copy, staged.downloadedFile);
    return {
      fingerprint: installFingerprint(copyId, version, staged.version, target, previous, next),
      checkFiles() {
        checkPrevious();
        checkNext();
      },
      handOff: (relaunch) => runInstaller(staged.downloadedFile, relaunch),
    };
  },

  async prepareRestore(copyId, version, fingerprint, relaunch) {
    const feed = await packagedFeed();
    const current = app.getVersion();
    const { previous, next } = await releaseDigests(feed, "exe", version, current);
    const copy = retainedInstaller(copyId);
    const installed = path.join(
      knownFolder(LOCAL_APP_DATA),
      feed.updaterCacheDirName,
      "installer.exe",
    );
    const checkNext = await checkArtifact(installed, next);
    const checkPrevious = await checkRetainedArtifact(copy, previous);
    const target = await verifyInstall(feed.publisherName, copy, installed);
    if (fingerprint !== installFingerprint(copyId, version, current, target, previous, next))
      throw new Error("The installation changed during the update.");
    return () => {
      checkNext();
      checkPrevious();
      runInstaller(copy, relaunch);
    };
  },

  async discardPreviousInstall(copyId) {
    await discardArtifact(retainedInstaller(copyId));
  },
};

// The native relauncher waits for the installed files. Never retry an NSIS
// refusal through the shell or with elevated privileges.
function runInstaller(file: string, relaunch: RelaunchInstaller): void {
  relaunch({ execPath: file, args: ["--updated", "/S", "--force-run", "/currentuser"] });
}

// Use the account's known folders even if the launching process redirected
// LOCALAPPDATA, SystemRoot or PATH. Keep the native binding lazy on other hosts.
function knownFolder(folder: number): string {
  const { load } = createRequire(import.meta.url)("koffi") as typeof import("koffi");
  const getFolder = load("shell32.dll").func(
    "int32_t __stdcall SHGetFolderPathW(void *, int, void *, uint32_t, void *)",
  );
  const buffer = Buffer.alloc(260 * 2);
  const status = getFolder(null, folder, null, 0, buffer);
  const directory = buffer.toString("utf16le").split("\0")[0];
  if (status !== 0 || !directory || !DAEMON_OPERATING_SYSTEMS.win32.isAbsoluteLocalPath(directory))
    throw new Error("The Windows installation folder is unavailable.");
  return directory;
}

function retainedInstaller(copyId: string): string {
  return path.join(knownFolder(LOCAL_APP_DATA), ".update-" + copyId, "previous.exe");
}

// electron-builder uses a version 5 UUID of the app id in its own namespace.
// Resolve just this registration without enumerating other installed apps.
function installationKey(): string {
  const namespace = Buffer.from("50e065bc313411e69bab38c9862bdaf3", "hex");
  const bytes = createHash("sha1").update(namespace).update(APP_BUNDLE_IDENTIFIER).digest();
  bytes[6] = (bytes.readUInt8(6) & 0x0f) | 0x50;
  bytes[8] = (bytes.readUInt8(8) & 0x3f) | 0x80;
  const id = bytes.toString("hex", 0, 16);
  return [id.slice(0, 8), id.slice(8, 12), id.slice(12, 16), id.slice(16, 20), id.slice(20)].join(
    "-",
  );
}

async function installedExecutable(): Promise<string> {
  const executable = app.getPath("exe");
  if (
    !DAEMON_OPERATING_SYSTEMS.win32.isAbsoluteLocalPath(executable) ||
    path.basename(executable) !== APP_DISPLAY_NAME + ".exe" ||
    (await realpath(executable)) !== executable
  )
    throw new Error("The installed app could not be located.");
  return executable;
}

async function verifyInstall(
  publisher: string | string[] | undefined,
  previous: string,
  current: string,
): Promise<string> {
  if (!publisher) throw new Error("The installed app has no verified Windows publisher.");
  const executable = await installedExecutable();
  const system = knownFolder(SYSTEM);
  const shell = path.join(system, "WindowsPowerShell", "v1.0");
  const { stdout } = await promisify(execFile)(
    path.join(shell, "powershell.exe"),
    ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", VERIFY_INSTALLER],
    {
      cwd: system,
      windowsHide: true,
      timeout: 10_000,
      maxBuffer: 4096,
      env: {
        SystemRoot: path.dirname(system),
        PATH: system,
        PSModulePath: path.join(shell, "Modules"),
        APP_EXE: executable,
        APP_VERSION: app.getVersion(),
        INSTALL_KEY: installationKey(),
        PREVIOUS: previous,
        CURRENT: current,
        PUBLISHERS: JSON.stringify(Array.isArray(publisher) ? publisher : [publisher]),
      },
    },
  );
  if (stdout !== "verified") throw new Error("The Windows installer could not be verified.");
  return executable;
}
