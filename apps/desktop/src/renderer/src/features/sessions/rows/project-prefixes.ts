import type { ProjectId, ProjectListEntry } from "@ai-sidekicks/contracts/project";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { placedPath } from "#renderer/lib/place.js";

/** A shared name needs its distinguishing prefix and a complete reading for hover and focus. */
export interface ProjectPrefix {
  readonly text: string;
  readonly description: string;
}

/** Distinguish shared names across the full project feed, independently of search and folds. */
export function projectPrefixes(
  projects: readonly ProjectListEntry[],
): ReadonlyMap<ProjectId, ProjectPrefix> {
  const prefixes = new Map<ProjectId, ProjectPrefix>();
  const names = Map.groupBy(projects, (project) => displayed(project.name));
  for (const [heading, siblings] of names) {
    if (siblings.length === 1) continue;
    const folders = siblings.map((project) => {
      const { folderPath } = project;
      const leaf = lastPathSegment(folderPath);
      const parent = folderPath.slice(0, folderPath.lastIndexOf(leaf)) || folderPath;
      return { project, leaf, remaining: parent, prefix: "", marker: "", text: "" };
    });

    // Two folders under one parent may have been given the same display name.
    const parents = Map.groupBy(folders, ({ remaining, project }) =>
      displayed(placedPath(remaining, project.place)),
    );
    for (const peers of parents.values()) {
      if (peers.length === 1) continue;
      const paths = Map.groupBy(peers, ({ leaf }) => displayed(leaf));
      for (const [leaf, tied] of paths) {
        // A canceled clone can share even its destination with another project.
        const length = distinguishingSuffix(tied.map(({ project }) => project.projectId));
        for (const folder of tied) {
          if (paths.size > 1 && leaf !== heading) folder.prefix = `${folder.leaf} ·`;
          if (length) folder.marker = `#${folder.project.projectId.slice(-length)} · `;
        }
      }
    }

    // Grow only the ambiguous suffixes. Preserve the separators as the service spelled them.
    let pending = folders;
    while (pending.length) {
      for (const folder of pending) {
        const segment = lastPathSegment(folder.remaining);
        const start = segment ? folder.remaining.lastIndexOf(segment) : 0;
        folder.prefix = folder.remaining.slice(start) + folder.prefix;
        folder.remaining = folder.remaining.slice(0, start);
        folder.text = folder.marker + placedPath(folder.prefix, folder.project.place);
      }
      const matches = Map.groupBy(pending, ({ text }) => displayed(text));
      pending = [];
      for (const peers of matches.values()) {
        for (const folder of peers) {
          if (peers.length > 1 && folder.remaining) {
            pending.push(folder);
            continue;
          }
          const { projectId, name, folderPath, place } = folder.project;
          const path = placedPath(folderPath, place);
          prefixes.set(projectId, {
            text: folder.text,
            description: heading === displayed(folder.leaf) ? path : `${name} · ${path}`,
          });
        }
      }
    }
  }
  return prefixes;
}

function displayed(text: string): string {
  return text.trim().replace(/\s+/gu, " ").normalize();
}

function distinguishingSuffix(ids: readonly ProjectId[]): number {
  if (ids.length < 2) return 0;
  let length = 1;
  while (
    ids.some((id) => id.length > length) &&
    new Set(ids.map((id) => id.slice(-length))).size < ids.length
  ) {
    length++;
  }
  return length;
}
