// The stock updater owns native verification and installation. A thrown
// error or an asynchronous refusal leaves the running bundle in charge.
import { autoUpdater } from "electron";
import type { AppUpdater } from "electron-updater";

import type { DaemonSupervisor } from "../daemon/supervisor.js";

/** The quit work of a running desktop. A CLI-only owner never installs. */
export interface DesktopInstall {
  readonly supervisor: Pick<DaemonSupervisor, "restartWhenIdle">;
  readonly saveWindows: () => Promise<void>;
  readonly beforeQuit: () => void;
}

/** Wait for the OS handoff. On macOS this event precedes all window closes. */
export async function installRelease(feed: AppUpdater, desktop: DesktopInstall): Promise<void> {
  await desktop.saveWindows();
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
