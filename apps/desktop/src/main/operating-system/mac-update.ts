// ShipIt can repair its own swap. Keep one additional copy for a service that
// fails after a successful swap. Never take a program or restore path from disk.
import { lstat, mkdir, realpath, rename, rm, rmdir } from "node:fs/promises";
import path from "node:path";
import { app } from "electron";

import { runProgram } from "../bridge/native/editors/program-runner.js";
import { OWNER_ONLY_FOLDER_MODE } from "../services/owner-only-file.js";
import type { InstallRecovery } from "./contract.js";
import { readOwnedPath } from "./ownership.js";
import { installFingerprint } from "./update/artifact.js";

const SIGN = "/usr/bin/codesign";
const PREVIOUS = "previous.app";
const REJECTED = "rejected.app";

/** Clone the running bundle on its volume and put it back only after verifying it again. */
export const macInstallRecovery: InstallRecovery = {
  destination: installedBundle,

  async keepPreviousInstall(copyId, staged) {
    const bundle = await installedBundle();
    const root = folder(copyId);
    if ((await lstat(bundle)).dev !== (await lstat(path.dirname(root))).dev)
      throw new Error("The app cannot be recovered across volumes.");
    await mkdir(root, { mode: OWNER_ONLY_FOLDER_MODE });
    const copy = path.join(root, PREVIOUS);
    await runProgram("/bin/cp", ["-c", "-R", bundle, copy]);
    await verifyCopy(copy, bundle, app.getVersion());
    return { fingerprint: installFingerprint(copyId, app.getVersion(), staged.version, bundle) };
  },

  async prepareRestore(copyId, version, fingerprint, relaunch) {
    const bundle = await installedBundle();
    if (installFingerprint(copyId, version, app.getVersion(), bundle) !== fingerprint)
      throw new Error("The installation changed during the update.");
    const root = folder(copyId);
    if (!readOwnedPath(root, "privateFolder")) throw new Error("The previous app is unavailable.");
    const copy = path.join(root, PREVIOUS);
    const rejected = path.join(root, REJECTED);
    if (readOwnedPath(rejected, "folder")) throw new Error("An earlier restore did not finish.");
    await verifyCopy(copy, bundle, version);
    return async () => {
      relaunch();
      await rename(bundle, rejected);
      try {
        await rename(copy, bundle);
      } catch (failure) {
        await rename(rejected, bundle);
        throw failure;
      }
    };
  },

  async discardPreviousInstall(copyId) {
    const root = folder(copyId);
    if (!readOwnedPath(root, "privateFolder")) return;
    for (const name of [PREVIOUS, REJECTED]) {
      const copy = path.join(root, name);
      if (readOwnedPath(copy, "folder")) await rm(copy, { recursive: true });
    }
    await rmdir(root);
  },
};

function folder(copyId: string): string {
  const profile = app.getPath("userData");
  if (!readOwnedPath(profile, "folder") || path.basename(copyId) !== copyId) {
    throw new Error("The app's private update folder is unavailable.");
  }
  return path.join(profile, ".update-" + copyId);
}

async function installedBundle(): Promise<string> {
  const bundle = path.resolve(process.resourcesPath, "../..");
  if (
    !app.isInApplicationsFolder() ||
    path.extname(bundle) !== ".app" ||
    (await realpath(bundle)) !== bundle
  ) {
    throw new Error("Could not verify the installed app’s location.");
  }
  return bundle;
}

// Require the same signer and app identity as the running installation. A
// private folder alone does not prove what executable a retained copy holds.
async function verifyCopy(copy: string, bundle: string, version: string): Promise<void> {
  if (!readOwnedPath(copy, "folder") || (await realpath(copy)) !== copy)
    throw new Error("No previous app found.");
  const text = await runProgram(SIGN, ["-d", "-r-", bundle], "diagnostics");
  const requirement = text
    .split("\n")
    .find((line) => line.startsWith("designated => "))
    ?.slice("designated => ".length)
    .trim();
  if (!requirement) throw new Error("Could not read the app’s signing requirement.");
  await runProgram(SIGN, ["--verify", "--strict", "--deep", "-R=" + requirement, copy]);
  const previous = await runProgram("/usr/bin/plutil", [
    "-extract",
    "CFBundleShortVersionString",
    "raw",
    "-o",
    "-",
    path.join(copy, "Contents", "Info.plist"),
  ]);
  if (previous.trim() !== version) throw new Error("The previous app version changed.");
}
