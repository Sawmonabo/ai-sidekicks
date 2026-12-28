import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

/** Only a known project archive hides a project and its live sessions from the directory. */
export function isProjectListed(project: ProjectListEntry | undefined): boolean {
  return project?.state !== "archived";
}

/** Permanent deletion is a recovery action, including after an unfinished create was closed. */
export function canDeleteSession(row: SessionListEntry): boolean {
  return !row.frozen && (row.historyDamage !== undefined || row.isCreateUnfinished === true);
}

/** Name the files the service will remove before a person confirms deletion. */
export function sessionDeletionQuestion(row: SessionListEntry): string {
  return row.shape === "chat"
    ? "Delete this session and its history permanently? This also deletes unshared chat files."
    : "Delete this session and its history permanently? The project files stay on disk.";
}
