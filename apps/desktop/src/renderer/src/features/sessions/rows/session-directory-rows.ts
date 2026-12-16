import { placedPath } from "#renderer/lib/place.js";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { sessionRowDetail } from "./list-row.js";

/**
 * Group the list using only its directory and the project feed. A session whose project has
 * yet to arrive remains reachable under Projects.
 */
export function sessionDirectoryRows(
  sessions: readonly SessionListEntry[],
  projects: readonly ProjectListEntry[],
  query: string,
): SessionDirectoryRows {
  const chats: SessionListEntry[] = [];
  const archived: SessionListEntry[] = [];
  const unlisted: SessionListEntry[] = [];
  const byId = new Map(projects.map((project) => [project.projectId, project]));
  const rowsByProject = new Map<string, SessionListEntry[]>();
  for (const row of sessions) {
    const project = row.shape === "project" ? byId.get(row.projectId) : undefined;
    if (row.state === "archived" || row.state === "closed" || project?.state === "archived") {
      archived.push(row);
    } else if (row.shape === "chat") {
      chats.push(row);
    } else if (project === undefined) {
      unlisted.push(row);
    } else {
      const rows = rowsByProject.get(row.projectId) ?? [];
      rows.push(row);
      rowsByProject.set(row.projectId, rows);
    }
  }
  const needle = query.trim().toLowerCase();
  const matching = (rows: readonly SessionListEntry[]): SessionListEntry[] =>
    rows
      .map((row) => {
        const project = row.shape === "project" ? byId.get(row.projectId) : undefined;
        const path =
          project === undefined ? undefined : placedPath(project.folderPath, project.place);
        return { row, rank: searchRank(row, path, needle) };
      })
      .filter(({ rank }) => rank !== Infinity)
      .sort((left, right) => left.rank - right.rank || comparePins(left.row, right.row))
      .map(({ row }) => row);

  const listed = projects
    .filter((project) => project.state !== "archived")
    .map((project): ListedProject => {
      const groups = new Map<string, { name: string; rows: SessionListEntry[] }>();
      const loose: SessionListEntry[] = [];
      for (const row of rowsByProject.get(project.projectId) ?? []) {
        if (row.shape === "project" && row.group !== undefined) {
          const group = groups.get(row.group.groupId) ?? { name: row.group.name, rows: [] };
          group.rows.push(row);
          groups.set(row.group.groupId, group);
        } else {
          loose.push(row);
        }
      }
      for (const group of groups.values()) {
        group.rows = matching(group.rows);
      }
      return { project, groups, rows: matching(loose) };
    });
  return {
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
  readonly groups: ReadonlyMap<
    string,
    { readonly name: string; readonly rows: SessionListEntry[] }
  >;
  readonly rows: readonly SessionListEntry[];
}

/** A search keeps the headers and the daemon's totals while filtering and ranking their rows. */
interface SessionDirectoryRows {
  readonly chats: readonly SessionListEntry[];
  readonly projects: readonly ListedProject[];
  readonly unlisted: readonly SessionListEntry[];
  readonly archived: readonly SessionListEntry[];
  readonly archivedCount: number;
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
