import type { PackageCacheClearTarget } from "@ai-sidekicks/contracts/daemon/config";
import type { DaemonWire } from "#shared/preload-api.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SettingsControl, SettingsControlWith } from "../../types.js";

const CACHE_HEADING = "Package cache";
const OPERATIONS_HEADING = "Restart or stop it";

/** The consequence under either control, then under the confirmation question. */
export const RUNNING_WORK_STOPS = "Running work stops";

/** Each cache has its own confirmation and an address for the initial button only. */
export const CACHE_CHOICES: readonly (SettingsControlWith<"heading"> & {
  readonly cache: PackageCacheClearTarget;
  readonly question: string;
})[] = [
  {
    cache: "bun",
    id: "clear-bun-cache",
    heading: CACHE_HEADING,
    label: "Clear Bun cache",
    question: "Clear the Bun package cache?",
  },
  {
    cache: "uv",
    id: "clear-uv-cache",
    heading: CACHE_HEADING,
    label: "Clear uv cache",
    question: "Clear the uv package cache?",
  },
  {
    cache: "all",
    id: "clear-all-cache",
    heading: CACHE_HEADING,
    label: "Clear all caches",
    question: "Clear both package caches?",
  },
];

/** Searchable Runtime controls in page order. */
export const RUNTIME_CONTROLS: Readonly<
  Record<
    | "state"
    | "stop"
    | "restart"
    | "cacheUsage"
    | "cacheCheck"
    | "foldersThisMachineCanReach"
    | "keepDiagnosticLogsFor"
    | "keepSessionsFor"
    | "packageCache"
    | "cacheLimit"
    | "cacheSize"
    | "deleteOldData"
    | "backups"
    | "backupFolder"
    | "backupNow"
    | "restore"
    | "exportAllData"
    | "eraseAllData"
    | "workflowPort"
    | "chainLimit"
    | "runTime"
    | "steps"
    | "spend"
    | "tokens"
    | "memory"
    | "traces"
    | "providerMessages",
    SettingsControl
  >
> = {
  state: { id: "state", label: "Connection state" },
  stop: { id: "stop", label: "Stop", heading: OPERATIONS_HEADING, hint: RUNNING_WORK_STOPS },
  restart: {
    id: "restart",
    label: "Restart",
    heading: OPERATIONS_HEADING,
    hint: RUNNING_WORK_STOPS,
  },
  foldersThisMachineCanReach: {
    id: "folders-this-machine-can-reach",
    label: "Folders this computer can reach",
  },
  keepDiagnosticLogsFor: {
    heading: "What it keeps",
    id: "keep-diagnostic-logs-for",
    label: "Keep diagnostic logs for",
  },
  keepSessionsFor: {
    heading: "What it keeps",
    id: "keep-sessions-for",
    label: "Keep sessions for",
  },
  packageCache: {
    id: "package-cache",
    label: CACHE_HEADING,
    hint: "Packages workflow steps download, kept so each is fetched once. Clearing them never breaks a step already installed.",
  },
  cacheLimit: { id: "cache-limit", label: "Cache limit", heading: CACHE_HEADING },
  cacheSize: {
    id: "cache-size",
    label: "Size per cache",
    heading: CACHE_HEADING,
    hint: "Enter bytes or a size such as 2 GiB.",
  },
  cacheUsage: { id: "cache-usage", label: "Current usage", heading: CACHE_HEADING },
  cacheCheck: { id: "cache-check", label: "Check again", heading: CACHE_HEADING },
  deleteOldData: { heading: "What it keeps", id: "delete-old-data", label: "Delete old data" },
  backups: { heading: "Backups", id: "backups", label: "Back up automatically" },
  backupFolder: { heading: "Backups", id: "backup-folder", label: "Back up to" },
  backupNow: { heading: "Backups", id: "backup-now", label: "Back up now" },
  restore: { heading: "Backups", id: "restore", label: "Restore…" },
  exportAllData: { id: "export-all-data", label: "Export all data" },
  eraseAllData: { id: "erase-all-data", label: "Erase all data" },
  workflowPort: { id: "workflow-port", label: "Port workflows listen on" },
  chainLimit: { id: "workflow-chain", label: "Ask me after one start leads to" },
  runTime: { id: "run-time", label: "Stop a run after" },
  steps: { id: "max-steps", label: "Max steps per turn" },
  spend: { id: "spend-limit", label: "Spend limit" },
  tokens: { id: "tokens-per-run", label: "Tokens per run" },
  memory: { id: "memory-cap", label: "Memory cap for tool processes" },
  traces: { id: "traces", label: "Record traces" },
  providerMessages: { id: "provider-messages", label: "Record raw provider messages" },
};

/** A link can read service status even without that computer's supervisor. */
export function supervisorControls(daemon: PlatformBridge["daemon"]):
  | {
      readonly stop: DaemonWire["requestStop"];
      readonly restart: DaemonWire["requestRestart"];
    }
  | undefined {
  return daemon.requestStop && daemon.requestRestart
    ? { stop: daemon.requestStop, restart: daemon.requestRestart }
    : undefined;
}

/** Restore stops the service, so it requires the install's offline backup reader too. */
export function backupRecovery(daemon: PlatformBridge["daemon"]):
  | {
      readonly restore: DaemonWire["requestRestore"];
      readonly read: DaemonWire["readBackups"];
    }
  | undefined {
  return daemon.requestRestore && daemon.readBackups
    ? { restore: daemon.requestRestore, read: daemon.readBackups }
    : undefined;
}

/** Expose only those Runtime controls a host can draw. */
export function runtimeControlList(bridge: PlatformBridge): readonly SettingsControl[] {
  const supervisor = supervisorControls(bridge.daemon);
  const recovery = backupRecovery(bridge.daemon);
  return Object.values(RUNTIME_CONTROLS).flatMap((control) => {
    if (
      !supervisor &&
      (control === RUNTIME_CONTROLS.state ||
        control === RUNTIME_CONTROLS.stop ||
        control === RUNTIME_CONTROLS.restart)
    )
      return [];
    if (!recovery && control === RUNTIME_CONTROLS.restore) return [];
    if (!bridge.native.exportData && control === RUNTIME_CONTROLS.exportAllData) return [];
    if (!bridge.daemon.requestErase && control === RUNTIME_CONTROLS.eraseAllData) return [];
    return control === RUNTIME_CONTROLS.cacheCheck ? [control, ...CACHE_CHOICES] : [control];
  });
}
