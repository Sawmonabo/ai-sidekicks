// A session's listing and its project, read off the window's shared session and project lists,
// for the views that name where a session works.

import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { listedSessionOf, type SessionDirectoryFeed } from "../../session/directory/state.js";
import { sessionDirectoryFeeds } from "../../session/directory/feeds.js";
import { useSessionDirectory } from "../../session/directory/useSessionDirectory.js";
import { projectLists, projectOfSession, type ProjectListFeed } from "../list.js";
import { useProjectList } from "./useProjectList.js";

/** A session's listing and, for a project session, its project; each absent until listed. */
export interface SessionProject {
  readonly session: SessionListEntry | undefined;
  readonly project: ProjectListEntry | undefined;
}

/** Follow both feeds while the caller has a session to look up. */
export function useSessionProject(
  directoryFeed: SessionDirectoryFeed,
  projectFeed: ProjectListFeed,
  sessionId: string | undefined,
): SessionProject & { readonly reading: boolean; readonly retry: (() => void) | undefined } {
  const directory = useSessionDirectory(directoryFeed, sessionId !== undefined);
  const session = sessionId === undefined ? undefined : listedSessionOf(directory, sessionId);
  const projects = useProjectList(projectFeed, sessionId !== undefined);
  const project = projectOfSession(projects, session);
  const reading =
    sessionId !== undefined &&
    (directory.status === "reading" ||
      (directory.status === "failed" && directory.retryStanding === "retrying") ||
      (session?.shape === "project" &&
        (projects.status === "reading" ||
          (projects.status === "failed" && projects.retryStanding === "retrying"))));
  const retry = reading
    ? undefined
    : directory.status === "failed"
      ? () => sessionDirectoryFeeds.reread(directoryFeed)
      : session?.shape === "project" && projects.status === "failed"
        ? () => projectLists.reread(projectFeed)
        : undefined;
  return { session, project, reading, retry };
}
