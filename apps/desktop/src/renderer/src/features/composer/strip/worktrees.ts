// What one row of the worktree popover reads from the daemon's status of a tree: its name, the
// base it branched off, the ahead and behind figures with a zero figure absent, the uncommitted
// count, who occupies it, and whether the app may remove it and why not; and the name a folder of
// the project reads by.

import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type {
  WorktreeId,
  WorktreeStatusReadResponse,
  WorktreeStatusRecord,
} from "@ai-sidekicks/contracts/worktree/lifecycle";

/** One worktree row's words and figures. */
export interface WorktreeRow {
  readonly path: string;
  readonly name: string;
  /** `off <base>` for a tree the app made, absent for one the person made. */
  readonly offBase: string | undefined;
  /** `↑<ahead>`, absent at zero or while unknown. */
  readonly ahead: string | undefined;
  /** `↓<behind>`, absent at zero or while unknown. */
  readonly behind: string | undefined;
  /** `<dirty> uncommitted`, absent with nothing uncommitted. */
  readonly uncommitted: string | undefined;
  /** The files changed and not committed, which a removal would discard. */
  readonly uncommittedFileCount: number;
  /** The commits not pushed, which a removal would discard. */
  readonly unpushedCommitCount: number;
  /** The sessions attached to it. */
  readonly occupyingSessionIds: readonly string[];
  /** The session whose agent runs in it, which holds its removal, or `undefined`. */
  readonly runningSessionId: string | undefined;
  /** The tree's id where the app made it, the only kind a person may remove here. */
  readonly removableWorktreeId: WorktreeId | undefined;
}

/** The row for `record`. */
export function readWorktreeRow(record: WorktreeStatusRecord): WorktreeRow {
  return {
    path: record.path,
    name: record.name,
    offBase: record.madeBy === "app" ? `off ${record.baseBranchName}` : undefined,
    ahead: figureOrAbsent("↑", record.ahead),
    behind: figureOrAbsent("↓", record.behind),
    uncommitted:
      record.uncommittedFileCount === 0
        ? undefined
        : `${String(record.uncommittedFileCount)} uncommitted`,
    uncommittedFileCount: record.uncommittedFileCount,
    unpushedCommitCount: record.unpushedCommitCount,
    occupyingSessionIds: record.occupyingSessionIds,
    runningSessionId: record.runningSessionId ?? undefined,
    removableWorktreeId: record.madeBy === "app" ? record.worktreeId : undefined,
  };
}

/**
 * Whether `path` is the project's own checkout, as the project lists its folder or as a read of
 * the trees found it.
 */
export function isProjectCheckout(
  path: string,
  project: Pick<ProjectListEntry, "folderPath">,
  status: WorktreeStatusReadResponse | undefined,
): boolean {
  return path === project.folderPath || path === status?.repoRoot.path;
}

/**
 * The name the folder at `path` reads by in `status`: the checkout's branch for the project's own
 * checkout, a tree's name for a tree, `undefined` for a folder `status` does not list.
 */
export function folderNameIn(
  status: WorktreeStatusReadResponse,
  project: Pick<ProjectListEntry, "folderPath">,
  path: string,
): string | undefined {
  return isProjectCheckout(path, project, status)
    ? status.repoRoot.branchName
    : status.worktrees.find((record) => record.path === path)?.name;
}

function figureOrAbsent(mark: string, figure: number | undefined): string | undefined {
  return figure === undefined || figure === 0 ? undefined : `${mark}${String(figure)}`;
}
