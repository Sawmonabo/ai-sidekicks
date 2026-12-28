// Retain both files and the receipt if the disk already changed and a relaunch failed.
import { randomUUID } from "node:crypto";
import { app, autoUpdater } from "electron";
import type { AppUpdater, UpdateDownloadedEvent } from "electron-updater";

import {
  PendingRelaunch,
  type MainOperatingSystem,
  type RelaunchInstaller,
} from "../../operating-system/contract.js";
import { relaunchArguments } from "../app-link.js";
import type { IdleRestart } from "../daemon/service/idle-restart.js";
import type { DaemonLink } from "../daemon/link/status.js";
import type { DaemonSupervisor } from "../daemon/supervisor.js";
import {
  isVerificationFailure,
  saveRecord,
  UnverifiedRelease,
  type UpdateRecord,
} from "./release.js";

/** The quit work of a running desktop. A CLI-only owner never installs. */
export interface DesktopInstall {
  readonly supervisor: Pick<
    DaemonSupervisor,
    "restartWhenIdle" | "rollbackInstall" | "requestStart" | "requireReadyRelease"
  >;
  readonly link: DaemonLink;
  readonly saveWindows: IdleRestart["saveWindows"];
  readonly beforeQuit: () => void;
}

/** Retain the previous install until its successor's service is ready. */
export async function installRelease(
  feed: AppUpdater,
  desktop: DesktopInstall,
  system: MainOperatingSystem,
  record: UpdateRecord,
  staged: UpdateDownloadedEvent,
  interrupted: PendingRelaunch | undefined,
): Promise<void> {
  if (interrupted) {
    const launch = await interrupted.prepare();
    launch();
    desktop.beforeQuit();
    app.quit();
    return;
  }
  const folder = app.getPath("userData");
  const recovery = system.installRecovery;
  const copyId = randomUUID();
  const install = { from: app.getVersion(), phase: "installing", copyId } as const;
  await saveRecord(folder, { ...record, install }, system);
  try {
    const kept = await recovery.keepPreviousInstall(copyId, staged);
    await saveRecord(
      folder,
      { ...record, install: { ...install, fingerprint: kept.fingerprint } },
      system,
    );
    if ("verifyNativeDownload" in kept) {
      await kept.verifyNativeDownload();
      await handOff(feed, desktop);
      return;
    }
    kept.checkFiles();
    kept.handOff(relaunchInstaller);
  } catch (failure) {
    if (failure instanceof PendingRelaunch) throw failure;
    const rejected = isVerificationFailure(failure);
    try {
      await recovery.discardPreviousInstall(copyId);
    } catch (error) {
      if (rejected)
        throw new UnverifiedRelease(
          "The update was rejected and its recovery copy could not be removed.",
          { cause: error },
        );
      throw error;
    } finally {
      // The updater clears a rejected stage together with its in-memory event.
      if (!rejected) await saveRecord(folder, record, system);
    }
    throw failure;
  }
  desktop.beforeQuit();
  app.quit();
}

/** Native Electron reports scheduling failures even though the declaration returns void. */
export const relaunchInstaller: RelaunchInstaller = (options) => {
  const scheduled: unknown = app.relaunch({ args: relaunchArguments(), ...options });
  if (scheduled === false) throw new Error("The app could not be launched.");
};

/** Wait for the OS handoff. On macOS this event precedes all window closes. */
async function handOff(feed: AppUpdater, desktop: DesktopInstall): Promise<void> {
  const accepted = Promise.withResolvers<void>();
  const beforeQuit = (): void => {
    accepted.resolve();
    desktop.beforeQuit();
  };
  autoUpdater.once("before-quit-for-update", beforeQuit);
  feed.once("error", accepted.reject);
  try {
    feed.quitAndInstall();
    await accepted.promise;
  } finally {
    autoUpdater.removeListener("before-quit-for-update", beforeQuit);
    feed.removeListener("error", accepted.reject);
  }
}
