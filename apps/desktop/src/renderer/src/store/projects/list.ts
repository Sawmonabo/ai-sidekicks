// The projects on the service, as a view can know them: read off one feed per window that every
// view reading the list shares, open while any of them reads it.

import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { lastPathSegment } from "#renderer/lib/path-segment.js";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { SharedFeeds, type Feed, type FeedFold } from "../shared-feed.js";

/**
 * What a view knows about the service's projects at one moment. `failed` carries no cause: the
 * cause goes to diagnostic capture, and the screen says only that the list could not be read, and
 * whether the feed still opens it again by itself.
 */
export type ProjectListState =
  | { readonly status: "reading" }
  | {
      readonly status: "served";
      readonly projects: readonly ProjectListEntry[];
      readonly isCurrent?: () => boolean;
    }
  | {
      readonly status: "failed";
      readonly retryStanding: RetryStanding;
      /** Keep the sessions list grouped during retries without authorizing a new destination. */
      readonly lastProjects: readonly ProjectListEntry[] | undefined;
    };

/**
 * One delivery on the project feed: the whole list as it now stands, or word it was lost, with
 * where the feed's own re-opens stand.
 */
export type ProjectListFrame =
  | {
      readonly kind: "list";
      readonly projects: readonly ProjectListEntry[];
      readonly isCurrent?: () => boolean;
    }
  | { readonly kind: "lost"; readonly retryStanding: RetryStanding };

/**
 * Open the service's project feed, handing each frame on, until the handle releases it. The
 * composition holds it stable per window.
 */
export type ProjectListFeed = Feed<ProjectListFrame>;

/** Last complete listing on this feed, including an empty answer, for display and row order. */
export function lastProjectListing(
  state: ProjectListState,
): readonly ProjectListEntry[] | undefined {
  if (state.status === "served") return state.projects;
  return state.status === "failed" ? state.lastProjects : undefined;
}

/** The listed project a session runs in. Only the sessions list uses a previous answer. */
export function projectOfSession(
  projects: ProjectListState,
  session: SessionListEntry | undefined,
  reading: "served" | "lastListed" = "served",
): ProjectListEntry | undefined {
  if (session?.shape !== "project" || (reading === "served" && projects.status !== "served")) {
    return undefined;
  }
  return lastProjectListing(projects)?.find((listed) => listed.projectId === session.projectId);
}

/** A project can be chosen unless a read has already ruled out its folder. */
export function canUseProjectFolder(project: ProjectListEntry): boolean {
  return (
    project.state === "active" &&
    project.isFolderGone !== true &&
    project.isDistributionRemoved !== true
  );
}

/** The same available Git worktree names the switcher and the approval's scope. */
export function sessionWorktreeName(
  session: SessionListEntry | undefined,
  project: ProjectListEntry | undefined,
): string | undefined {
  return session?.shape === "project" && project?.vcsType === "git" && canUseProjectFolder(project)
    ? (session.worktreeName ?? session.branch ?? project.name)
    : undefined;
}

/** A plain folder is identified by the folder itself, even if the project has a custom name. */
export function projectFolderLabel(
  project: Pick<ProjectListEntry, "name" | "folderPath" | "vcsType">,
): string {
  return project.vcsType === "none"
    ? lastPathSegment(project.folderPath) || project.name
    : project.name;
}

/** Reading until the list arrives, then each list, or failed once the feed is lost. */
const PROJECT_LIST_FOLD: FeedFold<ProjectListFrame, ProjectListState> = {
  initial: { status: "reading" },
  open: () => (state, frame) =>
    frame.kind === "list"
      ? {
          status: "served",
          projects: frame.projects,
          ...(frame.isCurrent && { isCurrent: frame.isCurrent }),
        }
      : {
          status: "failed",
          retryStanding: frame.retryStanding,
          lastProjects: lastProjectListing(state),
        },
};

/** The app's project lists, one per window's feed, each shared by the views reading it. */
export const projectLists: SharedFeeds<ProjectListFrame, ProjectListState> = new SharedFeeds(
  PROJECT_LIST_FOLD,
);
