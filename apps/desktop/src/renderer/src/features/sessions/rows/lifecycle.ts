import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

/** Rows kept apart from live sessions, including an interrupted deletion. */
export function isRetiredSession(row: SessionListEntry): boolean {
  return row.state === "archived" || row.state === "closed" || row.state === "purgeRequested";
}

/** Only a known project archive hides a project and its live sessions from the directory. */
export function isProjectListed(project: ProjectListEntry | undefined): boolean {
  return project?.state !== "archived";
}

/** A retired session or one awaiting a recovery decision opens read-only. */
export function canEditSession(row: SessionListEntry): boolean {
  return !isRetiredSession(row) && row.historyDamage === undefined;
}

/** A workflow's history has no chat workspace to copy into a project. */
export function canConvertSession(row: SessionListEntry): boolean {
  return row.shape === "chat" && row.workflowDefinitionId === undefined && canEditSession(row);
}

/** Permanent deletion is a recovery action, including after an unfinished create was closed. */
export function canDeleteSession(row: SessionListEntry): boolean {
  return row.historyDamage !== undefined || row.isCreateUnfinished === true;
}

/** Name the files the service will remove before a person confirms deletion. */
export function sessionDeletionQuestion(row: SessionListEntry): string {
  return row.shape === "chat"
    ? "Delete this session and its history permanently? This also deletes unshared chat files."
    : "Delete this session and its history permanently? The project files stay on disk.";
}
