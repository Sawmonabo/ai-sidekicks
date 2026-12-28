// ShipIt can repair its own swap. Keep one additional copy for a service that
// fails after a successful swap. Never take a program or restore path from disk.
import { unlinkSync } from "node:fs";
import { lstat, mkdir, realpath, rename, rm, rmdir } from "node:fs/promises";
import { userInfo } from "node:os";
import path from "node:path";
import { app, autoUpdater } from "electron";
import type { UpdateDownloadedEvent } from "electron-updater";

import { runProgram } from "../bridge/native/editors/program-runner.js";
import { OWNER_ONLY_FOLDER_MODE } from "../services/owner-only-file.js";
import { UnverifiedRelease } from "../services/update/release.js";
import type { InstallRecovery } from "./contract.js";
import { readOwnedPath } from "./ownership.js";
import { checkArtifact, installFingerprint, packagedFeed } from "./update/artifact.js";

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
    return {
      fingerprint: installFingerprint(copyId, app.getVersion(), staged.version, bundle),
      verifyNativeDownload: () => verifyNativeDownload(staged),
    };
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

// Only after the service stops, let Squirrel fetch from MacUpdater's authenticated
// local proxy. Calling quitAndInstall before acceptance leaves a permanent
// update-downloaded listener on every refusal.
async function verifyNativeDownload(staged: UpdateDownloadedEvent): Promise<void> {
  const accepted = Promise.withResolvers<void>();
  const downloaded = (): void => accepted.resolve();
  const unavailable = (): void => accepted.reject(new Error("The staged update is unavailable."));
  autoUpdater.once("update-downloaded", downloaded);
  autoUpdater.once("update-not-available", unavailable);
  autoUpdater.once("error", accepted.reject);
  try {
    autoUpdater.checkForUpdates();
    await accepted.promise;
  } catch (failure) {
    if (
      !(
        failure instanceof Error &&
        "domain" in failure &&
        failure.domain === "SQRLCodeSignatureErrorDomain" &&
        "code" in failure &&
        failure.code === -1
      )
    )
      throw failure;
    try {
      await discardRejectedArchive(staged);
    } catch (error) {
      throw new UnverifiedRelease(
        "The update signature was rejected. The cached download could not be removed.",
        { cause: error },
      );
    }
    throw new UnverifiedRelease("The update signature was rejected.", { cause: failure });
  } finally {
    autoUpdater.removeListener("update-downloaded", downloaded);
    autoUpdater.removeListener("update-not-available", unavailable);
    autoUpdater.removeListener("error", accepted.reject);
  }
}

// The updater otherwise reuses a same-process download by existence alone.
// Authenticate only the actual event's ZIP, never a path from the receipt.
async function discardRejectedArchive(staged: UpdateDownloadedEvent): Promise<void> {
  const feed = await packagedFeed();
  const pending = path.join(
    userInfo().homedir,
    "Library",
    "Caches",
    feed.updaterCacheDirName,
    "pending",
  );
  const file = staged.downloadedFile;
  const name = path.basename(file);
  const directory = readOwnedPath(pending, "folder");
  const selected = staged.files.find(
    (entry) =>
      path.basename(decodeURIComponent(new URL(entry.url, "https://github.com/").pathname)) ===
      name,
  );
  if (
    !selected ||
    path.extname(name).toLowerCase() !== ".zip" ||
    path.join(pending, name) !== file ||
    !directory ||
    (directory.mode & 0o022n) !== 0n ||
    (await lstat(file, { bigint: true })).uid !== directory.uid
  )
    throw new Error("Could not identify the staged download.");
  const check = await checkArtifact(file, selected.sha512);
  check();
  unlinkSync(file);
}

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
