// Package the native desktop with its own service and the app identifier shared by the
// installer, the desktop and notification history. The Windows installer creates the Start
// menu shortcut. On macOS the service and the app are signed with the same identity.

import { spawn } from "node:child_process";
import { copyFile, mkdir, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { createInterface } from "node:readline";

import { APP_BUNDLE_IDENTIFIER, DAEMON_LAUNCHD_LABEL } from "@ai-sidekicks/contracts/app-identity";
import { build, Platform } from "electron-builder";
import { writeLauncherIcon } from "./launcher-icon.ts";

/** The desktop package's root, where electron-builder reads its configuration. */
const PACKAGE_ROOT = path.resolve(import.meta.dirname, "..");

/** The folder `electron-builder.yml` copies into the app's resources as `service/`. */
const SERVICE_FOLDER = path.join(PACKAGE_ROOT, "out", "service");

/** The Cargo binaries the app carries: the daemon main starts and the command line. */
const SERVICE_PROGRAM_NAMES = ["sidekicks-daemon", "sidekicks"] as const;

/** One line of Cargo's JSON output, as far as this script reads it. */
interface CargoMessage {
  readonly reason?: string;
  readonly target?: { readonly name?: string; readonly kind?: readonly string[] };
  readonly executable?: string | null;
}

/**
 * Builds the service programs in the release profile and copies them into `out/service/bin/`.
 * Throws when Cargo fails or names no executable for one of them.
 */
async function buildServicePrograms(): Promise<void> {
  const cargo = spawn(
    process.platform === "darwin" ? "cargo" : "mbx",
    [
      "build",
      "--release",
      "--locked",
      "--message-format=json-render-diagnostics",
      ...SERVICE_PROGRAM_NAMES.flatMap((name) => ["--bin", name]),
    ],
    { cwd: PACKAGE_ROOT, stdio: ["ignore", "pipe", "inherit"] },
  );
  const exit = new Promise<number | null>((resolve, reject) => {
    cargo.once("error", reject);
    cargo.once("close", resolve);
  });
  // Cargo writes where each program landed, which the build cache may move out of `target/`.
  const executables = new Map<string, string>();
  for await (const line of createInterface({ input: cargo.stdout })) {
    const message = JSON.parse(line) as CargoMessage;
    const name = message.target?.name;
    if (
      message.reason === "compiler-artifact" &&
      message.target?.kind?.includes("bin") === true &&
      name !== undefined &&
      typeof message.executable === "string"
    ) {
      executables.set(name, message.executable);
    }
  }
  const code = await exit;
  if (code !== 0) {
    throw new Error(`cargo build of the service programs exited with ${String(code)}`);
  }
  const binFolder = path.join(SERVICE_FOLDER, "bin");
  await rm(SERVICE_FOLDER, { recursive: true, force: true });
  await mkdir(binFolder, { recursive: true });
  for (const name of SERVICE_PROGRAM_NAMES) {
    const executable = executables.get(name);
    if (executable === undefined) {
      throw new Error(`cargo build named no executable for ${name}`);
    }
    await copyFile(executable, path.join(binFolder, path.basename(executable)));
  }
}

/** Write the agent before signing. BundleProgram follows the app when it moves. */
async function loginAgentFiles() {
  const name = `${DAEMON_LAUNCHD_LABEL}.plist`;
  const from = path.join(PACKAGE_ROOT, "out", name);
  const program = path.posix.join("Contents/Resources/service/bin", SERVICE_PROGRAM_NAMES[0]);
  await writeFile(from, `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>${DAEMON_LAUNCHD_LABEL}</string>
  <key>BundleProgram</key><string>${program}</string>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
`);
  return [{from, to: `Library/LaunchAgents/${name}`}];
}

if (process.platform === "darwin" && (process.env["CSC_NAME"]?.trim() ?? "") === "") {
  throw new Error(
    "CSC_NAME names no signing identity: set it to the name of the identity to sign with, as " +
      "`security find-identity -v -p codesigning` lists it",
  );
}
// Keep the Linux service on disk after the app quits. A self-unmounting image takes its
// executable and the program it must start for an unattended notification away with it.
const targets =
  process.platform === "win32"
    ? Platform.WINDOWS.createTarget("nsis")
    : process.platform === "linux"
      ? Platform.LINUX.createTarget("dir")
      : Platform.MAC.createTarget("dir");
await buildServicePrograms();
await build({
  projectDir: PACKAGE_ROOT,
  targets,
  // A packaged Mac app the daemon cannot admit by its signature never connects, so a name that
  // matches no identity fails the build rather than leaving the app unsigned.
  config: {
    appId: APP_BUNDLE_IDENTIFIER,
    forceCodeSigning: process.platform === "darwin",
    extraMetadata: { desktopName: `${APP_BUNDLE_IDENTIFIER}.desktop` },
    ...(process.platform === "darwin" ? { extraFiles: await loginAgentFiles() } : { icon: await writeLauncherIcon() }),
  },
});
