// A command-only process never starts the service, swaps the app or clears a failure.
import { app } from "electron";
import type { MainOperatingSystem } from "../../operating-system/contract.js";
import { relaunchInstaller, type DesktopInstall } from "./install.js";
import { clearRecord, saveRecord, type UpdateRecord } from "./release.js";

/** Reconcile the running release with the installer and the supervisor's actual startup result. */
export async function finishInstall(
  record: UpdateRecord,
  desktop: DesktopInstall,
  system: MainOperatingSystem,
  retry: boolean,
  onRestore: () => void,
): Promise<UpdateRecord | undefined> {
  const { install, latest } = record;
  if (!install) return record;
  const { from, copyId, fingerprint } = install;
  const recovery = system.installRecovery;
  const folder = app.getPath("userData");
  const previous = app.getVersion() === from;

  // Only a compatible, version-matched service can reach connected. A disabled
  // login item is a preference, so retain the copy until a later start.
  const result = Promise.withResolvers<void>();
  const stop = desktop.link.subscribe(({ connection, cannotStart }) => {
    if (
      connection.kind === "connected" ||
      (connection.kind === "degraded" && cannotStart?.reason !== "turnedOffInLoginItems")
    )
      result.resolve();
  });
  await result.promise;
  stop();
  if (desktop.link.state.connection.kind === "connected" && desktop.link.client) {
    if (copyId) await recovery.discardPreviousInstall(copyId);
    if (previous) {
      // A refused install leaves the staged release available. Only the old
      // pair returning after a service failure retires that release.
      const next: UpdateRecord =
        install.phase === "installing"
          ? { latest, staged: record.staged }
          : { latest, install: { from, phase: "rolledBack", cause: "serviceStartFailed" } };
      await saveRecord(folder, next, system);
      return next;
    }
    await clearRecord(folder, system);
    return undefined;
  }

  // The restored app itself may fail to start its service. Also, a scheduled
  // installer can exit without replacing anything. Neither warrants a restart loop.
  if (previous || !copyId || !fingerprint || (install.phase !== "installing" && !retry)) {
    throw new Error("The background service failed to start after the update.");
  }

  await desktop.supervisor.rollbackInstall(async () => {
    onRestore();
    await saveRecord(
      folder,
      { latest, install: { ...install, phase: "restoring", cause: "serviceStartFailed" } },
      system,
    );
    await recovery.putBackPreviousInstall(copyId, from, fingerprint, relaunchInstaller);
    app.exit(0);
  });
  return record;
}
