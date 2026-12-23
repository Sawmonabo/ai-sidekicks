// Which attached project a root the service names is, by its folder and its distribution.

import type { McpServerInventoryEntry } from "@ai-sidekicks/contracts/mcp/server";
import type { PlacedPath } from "@ai-sidekicks/contracts/place";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";

/** Whether `root` is `project`'s folder, in that project's distribution. */
export function isProjectRoot(project: ProjectListEntry, root: PlacedPath): boolean {
  const projectDistro = typeof project.place === "object" ? project.place.distro : undefined;
  return root.path === project.folderPath && root.place?.distro === projectDistro;
}

/** Whether the server is switched off in the project's folder and distribution. */
export function isSwitchedOffIn(
  entry: McpServerInventoryEntry,
  project: ProjectListEntry,
): boolean {
  return (entry.disabledIn ?? []).some(
    (origin) => "path" in origin && isProjectRoot(project, origin),
  );
}
