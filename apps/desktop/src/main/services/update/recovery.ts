// Only the running desktop resolves a pending install. Inspecting the feed from
// the command line must never start the service, swap an app or clear a failure.
import { app } from "electron";

import type { MainOperatingSystem } from "../../operating-system/contract.js";
import { relaunchArguments } from "../app-link.js";
import type { DesktopInstall } from "./install.js";
import { clearRecord, saveRecord, type UpdateRecord } from "./release.js";

/** Resolve the native handoff or watch the newly installed service's first start. */
export async function finishInstall(
  record: UpdateRecord,
  desktop: DesktopInstall,
  system: MainOperatingSystem,
): Promise<UpdateRecord | undefined> {
  const { install, latest } = record;
  if (!install) return record;
  const { from, copyId } = install;
  const recovery = system.installRecovery;
  const folder = app.getPath("userData");
  if (app.getVersion() === from) {
    // Either the native installer never swapped the app or this is the first
    // launch after putting it back. Only the latter retires the failed release.
    if (copyId) await recovery?.discardPreviousInstall(copyId);
    const next: UpdateRecord =
      install.phase === "rolledBack"
        ? { latest, install: { ...install, copyId: undefined } }
        : { latest, staged: record.staged };
    if (copyId || install.phase === "installing") await saveRecord(folder, next, system);
    return next;
  }

  // Degraded is the supervisor's terminal decision after its own attempts.
  // A disabled login item is a preference. Keep the copy and await a later start.
  const result = Promise.withResolvers<"connected" | "failed">();
  const canRestore = recovery && copyId && install.phase === "installing";
  const stop = desktop.link.subscribe(({ connection, cannotStart }) => {
    if (connection.kind === "connected") result.resolve("connected");
    else if (
      connection.kind === "degraded" &&
      canRestore &&
      cannotStart?.reason !== "turnedOffInLoginItems"
    )
      result.resolve("failed");
  });
  const outcome = await result.promise;
  stop();
  if (outcome === "connected") {
    if (copyId) await recovery?.discardPreviousInstall(copyId);
    await clearRecord(folder);
    return undefined;
  }
  if (recovery && copyId) {
    await desktop.supervisor.rollbackInstall(async () => {
      await saveRecord(
        folder,
        { latest, install: { from, copyId, phase: "rolledBack", cause: "serviceStartFailed" } },
        system,
      );
      await recovery.putBackPreviousInstall(copyId, from, () =>
        app.relaunch({ args: relaunchArguments() }),
      );
      app.exit(0);
    });
  }
  return record;
}
