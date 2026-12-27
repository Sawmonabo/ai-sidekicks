import { chmodSync } from "node:fs";
import { lstat, realpath, statfs } from "node:fs/promises";
import { createRequire } from "node:module";
import path from "node:path";
import { app } from "electron";
import { PendingRelaunch, type InstallRecovery, type RelaunchInstaller } from "../contract.js";
import { readOwnedPath } from "../ownership.js";
import {
  checkArtifact,
  checkRetainedArtifact,
  discardArtifact,
  installFingerprint,
  keepArtifact,
  packagedFeed,
  releaseDigests,
} from "./artifact.js";

const FUSE_SUPER_MAGIC = 0x65735546;
const RENAME_EXCHANGE = 2;

/** Check the actual mount before the updater can use APPIMAGE for differential downloads. */
export async function installedAppImage(): Promise<string | undefined> {
  const image = process.env["APPIMAGE"];
  const mount = path.dirname(process.execPath);
  if (
    !image ||
    !path.isAbsolute(image) ||
    process.env["APPDIR"] !== mount ||
    path.dirname(process.resourcesPath) !== mount ||
    (await statfs(mount)).type !== FUSE_SUPER_MAGIC ||
    (await realpath(image)) !== image
  )
    return undefined;
  const directory = readOwnedPath(path.dirname(image), "folder");
  const entry = await lstat(image);
  if (
    !directory ||
    (directory.mode & 0o022n) !== 0n ||
    !entry.isFile() ||
    entry.nlink !== 1 ||
    entry.uid !== process.getuid?.() ||
    (entry.mode & 0o122) !== 0o100
  )
    return undefined;
  return image;
}

/** Keep the original filename and always exchange on the outer image's own volume. */
export const linuxInstallRecovery: InstallRecovery = {
  destination: requiredImage,

  async keepPreviousInstall(copyId, staged) {
    const { image, copy } = await imagePaths(copyId);
    const version = app.getVersion();
    const { previous, next } = await releaseDigests(
      await packagedFeed(),
      "AppImage",
      version,
      staged,
    );
    const checkNext = await keepArtifact(staged.downloadedFile, copy, next);
    const checkPrevious = await checkArtifact(image, previous);
    return {
      fingerprint: installFingerprint(copyId, version, staged.version, image, previous, next),
      checkFiles() {
        checkPrevious();
        checkNext();
      },
      handOff: (relaunch) => exchange(image, copy, next, previous, relaunch),
    };
  },

  async putBackPreviousInstall(copyId, version, fingerprint, relaunch) {
    const { image, copy } = await imagePaths(copyId);
    const current = app.getVersion();
    const { previous, next } = await releaseDigests(
      await packagedFeed(),
      "AppImage",
      version,
      current,
    );
    if (fingerprint !== installFingerprint(copyId, version, current, image, previous, next))
      throw new Error("The installation changed during the update.");
    const checkNext = await checkArtifact(image, next);
    const checkPrevious = await checkRetainedArtifact(copy, previous);
    checkNext();
    checkPrevious();
    exchange(image, copy, previous, next, relaunch);
  },

  async discardPreviousInstall(copyId) {
    await discardArtifact((await imagePaths(copyId)).copy);
  },
};

async function requiredImage(): Promise<string> {
  const image = await installedAppImage();
  if (!image) throw new Error("The installed AppImage could not be located.");
  return image;
}

async function imagePaths(copyId: string): Promise<{ image: string; copy: string }> {
  const image = await requiredImage();
  return { image, copy: path.join(path.dirname(image), ".update-" + copyId, "alternate.AppImage") };
}

// The stock install unlinks the old image before running mv. Exchange the two
// complete images in one operation instead. The private slot now holds the old
// inode even if the desktop exits before the next launch.
function exchange(
  image: string,
  copy: string,
  digest: string,
  retainedDigest: string,
  relaunch: RelaunchInstaller,
): void {
  const { load } = createRequire(import.meta.url)("koffi") as typeof import("koffi");
  const rename = load("libc.so.6").func(
    "int renameat2(int, const char *, int, const char *, unsigned int)",
  );
  const swap = (): void => {
    // Both paths are absolute, so the directory file descriptors are ignored.
    if (rename(-1, image, -1, copy, RENAME_EXCHANGE) !== 0)
      throw new Error("The AppImage could not be exchanged.");
  };
  swap();
  const launch = (): void => relaunch({ execPath: image, args: [] });
  try {
    chmodSync(copy, 0o700);
    // The inner executable belongs to a mount that goes away on exit.
    launch();
  } catch (error) {
    try {
      swap();
    } catch (failure) {
      throw new PendingRelaunch(async () => {
        if ((await requiredImage()) !== image) throw new Error("The AppImage moved.");
        const check = await checkArtifact(image, digest);
        const checkRetained = await checkRetainedArtifact(copy, retainedDigest);
        check();
        checkRetained();
        launch();
      }, failure);
    }
    throw error;
  }
}
