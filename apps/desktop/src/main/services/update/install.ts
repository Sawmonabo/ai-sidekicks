// The stock updater owns native verification and installation. A thrown
// error or an asynchronous refusal leaves the running bundle in charge.
import { randomUUID } from "node:crypto";
import { app, autoUpdater } from "electron";
import type { AppUpdater } from "electron-updater";

import type { MainOperatingSystem } from "../../operating-system/contract.js";
import type { IdleRestart } from "../daemon/service/idle-restart.js";
import type { DaemonLink } from "../daemon/link/status.js";
import type { DaemonSupervisor } from "../daemon/supervisor.js";
import { saveRecord, type UpdateRecord } from "./release.js";

/** The quit work of a running desktop. A CLI-only owner never installs. */
export interface DesktopInstall {
  readonly supervisor: Pick<
    DaemonSupervisor,
    "restartWhenIdle" | "rollbackInstall" | "requestStart"
  >;
  readonly link: DaemonLink;
  readonly saveWindows: IdleRestart["saveWindows"];
  readonly closePreview: () => Promise<void>;
  readonly beforeQuit: () => void;
}

/** Retain the previous install until its successor's first verified link. */
export async function installRelease(
  feed: AppUpdater,
  desktop: DesktopInstall,
  system: MainOperatingSystem,
  record: UpdateRecord,
): Promise<void> {
  const folder = app.getPath("userData");
  const recovery = system.installRecovery;
  const install = { from: app.getVersion(), phase: "installing" } as const;
  const copyId = recovery && randomUUID();
  await saveRecord(folder, { ...record, install: { ...install, copyId } }, system);
  try {
    if (recovery && copyId && !(await recovery.keepPreviousInstall(copyId))) {
      await saveRecord(folder, { ...record, install }, system);
    }
    await desktop.closePreview();
    await handOff(feed, desktop);
  } catch (failure) {
    try {
      if (copyId) await recovery?.discardPreviousInstall(copyId);
    } finally {
      await saveRecord(folder, record, system);
    }
    throw failure;
  }
}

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
