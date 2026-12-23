import type { SettingsControl } from "../../types.js";

/** Searchable Runtime controls in page order. */
export const RUNTIME_CONTROLS: Readonly<
  Record<
    | "state"
    | "foldersThisMachineCanReach"
    | "keepDiagnosticLogsFor"
    | "keepSessionsFor"
    | "packageCache"
    | "cacheLimit"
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
  state: { id: "state", label: "State" },
  foldersThisMachineCanReach: {
    id: "folders-this-machine-can-reach",
    label: "Folders this computer can reach",
  },
  keepDiagnosticLogsFor: { id: "keep-diagnostic-logs-for", label: "Keep diagnostic logs for" },
  keepSessionsFor: { id: "keep-sessions-for", label: "Keep sessions for" },
  packageCache: { id: "package-cache", label: "Package cache" },
  cacheLimit: { id: "cache-limit", label: "Cache limit" },
  deleteOldData: { id: "delete-old-data", label: "Delete old data" },
  backups: { id: "backups", label: "Back up automatically" },
  backupFolder: { id: "backup-folder", label: "Back up to" },
  backupNow: { id: "backup-now", label: "Back up now" },
  restore: { id: "restore", label: "Restore…" },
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
