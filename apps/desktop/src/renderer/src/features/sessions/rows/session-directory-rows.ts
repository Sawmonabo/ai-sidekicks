import { placedPath } from "#renderer/lib/place.js";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionGroupId } from "@ai-sidekicks/contracts/session/groups";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import type { SessionEdit } from "../hooks/useSessionActions.js";
import { isRetiredSession } from "#renderer/store/session/directory/state.js";
import { isProjectListed } from "./lifecycle.js";
import { sessionRowDetail } from "./list-row.js";

/**
 * Group the list using only its directory and the project feed. A session whose project has
 * yet to arrive remains reachable under Projects.
 */
export function sessionDirectoryRows(
  sessions: readonly SessionListEntry[],
  projects: readonly ProjectListEntry[],
  query: string,
  edit?: SessionEdit,
): SessionDirectoryRows {
  const chats: SessionListEntry[] = [];
  const archived: SessionListEntry[] = [];
  const unlisted: SessionListEntry[] = [];
  const byId = new Map(projects.map((project) => [project.projectId, project]));
  const rowsByProject = new Map<string, SessionListEntry[]>();
  let hasSessions = false;
  for (const row of sessions) {
    const project = row.shape === "project" ? byId.get(row.projectId) : undefined;
    if (isRetiredSession(row)) {
      archived.push(row);
    } else if (row.shape === "chat") {
      chats.push(row);
    } else if (project === undefined) {
      unlisted.push(row);
    } else {
      // Archiving a project leaves its sessions alone. Keep an editor mounted until it closes.
      if (!isProjectListed(project) && !ownsEditor(row, edit)) continue;
      const rows = rowsByProject.get(row.projectId) ?? [];
      rows.push(row);
      rowsByProject.set(row.projectId, rows);
    }
    hasSessions = true;
  }
  const needle = query.trim().toLowerCase();
  const matching = (rows: readonly SessionListEntry[]): SessionListEntry[] =>
    rows
      .map((row) => {
        const project = row.shape === "project" ? byId.get(row.projectId) : undefined;
        const path =
          project === undefined ? undefined : placedPath(project.folderPath, project.place);
        const matchesGroup =
          project?.name.toLowerCase().includes(needle) ||
          (row.shape === "project" && row.group?.name.toLowerCase().includes(needle));
        return { row, rank: matchesGroup ? 0 : searchRank(row, path, needle) };
      })
      .filter(({ rank }) => rank !== Infinity)
      .sort((left, right) => left.rank - right.rank || comparePins(left.row, right.row))
      .map(({ row }) => row);

  const listed = projects
    .filter((project) => isProjectListed(project) || rowsByProject.has(project.projectId))
    .map((project): ListedProject => {
      const groups = new Map<SessionGroupId, ListedGroup>();
      const loose: SessionListEntry[] = [];
      const allRows = rowsByProject.get(project.projectId) ?? [];
      for (const row of allRows) {
        if (row.shape === "project" && row.group !== undefined) {
          const group: ListedGroup = groups.get(row.group.groupId) ?? {
            name: row.group.name,
            rows: [],
            count: 0,
          };
          group.count += 1;
          group.rows.push(row);
          groups.set(row.group.groupId, group);
        } else {
          loose.push(row);
        }
      }
      for (const group of groups.values()) {
        group.rows = matching(group.rows);
      }
      const rows = matching(loose);
      const hasMatches =
        rows.length > 0 || Array.from(groups.values()).some((group) => group.rows.length > 0);
      return { project, groups, rows, allRows, hasMatches };
    });
  return {
    hasSessions,
    chats: matching(chats),
    projects: listed,
    unlisted: matching(unlisted),
    archived: matching(archived),
    archivedCount: archived.length,
  };
}

/** A project, including groups above the sessions that belong directly to it. */
interface ListedProject {
  readonly project: ProjectListEntry;
  readonly groups: ReadonlyMap<SessionGroupId, ListedGroup>;
  readonly rows: readonly SessionListEntry[];
  /** Searching changes the rows shown, never the project's activity. */
  readonly allRows: readonly SessionListEntry[];
  readonly hasMatches: boolean;
}

interface ListedGroup {
  readonly name: string;
  rows: SessionListEntry[];
  count: number;
}

/** A search keeps the headers and the daemon's totals while filtering and ranking their rows. */
interface SessionDirectoryRows {
  readonly hasSessions: boolean;
  readonly chats: readonly SessionListEntry[];
  readonly projects: readonly ListedProject[];
  readonly unlisted: readonly SessionListEntry[];
  readonly archived: readonly SessionListEntry[];
  readonly archivedCount: number;
}

function ownsEditor(
  row: Extract<SessionListEntry, { shape: "project" }>,
  edit?: SessionEdit,
): boolean {
  if (edit?.kind === "renameGroup") return row.group?.groupId === edit.groupId;
  if (edit?.kind === "newGroup") return edit.row.sessionId === row.sessionId;
  return edit?.kind === "rename" && edit.source === "row" && edit.sessionId === row.sessionId;
}

function searchRank(row: SessionListEntry, path: string | undefined, needle: string): number {
  if (needle.length === 0) {
    return 0;
  }
  const title = sessionDisplayTitleOf(row).text.toLowerCase();
  if (title.startsWith(needle)) {
    return 0;
  }
  if (title.includes(needle)) {
    return 1;
  }
  return sessionRowDetail(row)?.toLowerCase().includes(needle) ||
    path?.toLowerCase().includes(needle)
    ? 2
    : Infinity;
}

// A status change leaves the row under the pointer. Only pinning changes its order.
function comparePins(left: SessionListEntry, right: SessionListEntry): number {
  if (left.pinnedAt === undefined) {
    return right.pinnedAt === undefined ? 0 : 1;
  }
  if (right.pinnedAt === undefined) {
    return -1;
  }
  return compareInstants(parseInstant(left.pinnedAt), parseInstant(right.pinnedAt), "oldest-first");
}
