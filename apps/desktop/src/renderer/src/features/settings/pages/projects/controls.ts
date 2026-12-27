import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import { lastProjectListing, type ProjectListState } from "#renderer/store/projects/list.js";
import type { SettingsControl } from "../../types.js";

/** The controls inside an attached project's disclosure. */
export type ActiveProjectControls = Extract<
  ReturnType<typeof projectControls>,
  { kind: "active" }
>["controls"];

/** The findable rows above the projects attached to this computer. */
export const PROJECT_CONTROLS: Readonly<
  Record<"clone" | "environment" | "branch" | "projects", SettingsControl>
> = {
  clone: {
    id: "clone-folder",
    label: "Clone new repositories into",
    hint: "Clone repository… in the session picker puts each repository in a folder of its own here.",
  },
  environment: {
    id: "environment",
    heading: "Every project",
    label: "Environment variables",
    hint: "Passed to every process the app starts. A project can set its own row of the same name.",
  },
  branch: {
    id: "branch-names",
    heading: "Every project",
    label: "Branch names",
    hint:
      "{title} is the name typed on the new-worktree form and appears once. " +
      "{session} is the session's short id and is optional.",
  },
  projects: { id: "projects", label: "Projects on this computer" },
};

/** Projects and search use the same attachments and section order. */
export function settingsProjectRows(state: ProjectListState) {
  const entries =
    lastProjectListing(state)?.filter((project) => project.repoMountId !== null) ?? [];
  return {
    entries,
    active: entries.filter((project) => project.state === "active"),
    archived: entries.filter((project) => project.state === "archived"),
  };
}

/** Only the project name appears in search. Its stable id addresses each field. */
export function projectControls(project: ProjectListEntry) {
  const { projectId, name: heading, place } = project;
  if (project.isDistributionRemoved && typeof place === "object") {
    return {
      kind: "removed",
      distro: place.distro,
      controls: { remove: { id: `remove-${projectId}`, label: "Remove", heading } },
    } as const;
  }
  if (project.state === "archived") {
    return {
      kind: "archived",
      controls: { archive: { id: `unarchive-${projectId}`, label: "Unarchive", heading } },
    } as const;
  }
  const setup = {
    id: projectId,
    label: "After creating a worktree",
    heading,
    hint: "These never ask for approval.",
  };
  const setupHeading = `${heading} › ${setup.label}`;
  return {
    kind: "active",
    controls: {
      setup,
      files: { id: `files-${projectId}`, label: "Files to copy", heading: setupHeading },
      commands: {
        id: `commands-${projectId}`,
        label: "Commands to run, in order",
        heading: setupHeading,
      },
      timeout: { id: `timeout-${projectId}`, label: "Give up after", heading: setupHeading },
      environment: {
        id: `environment-${projectId}`,
        label: PROJECT_CONTROLS.environment.label,
        heading,
        hint: "Passed to every process this project’s sessions start. A name here wins over the same name in Every project.",
      },
      branch: { id: `branch-${projectId}`, label: "Branch names for this project", heading },
      rename: { id: `rename-${projectId}`, label: "Rename", heading },
      editor: { id: `editor-${projectId}`, label: "Open in editor", heading },
      archive: { id: `archive-${projectId}`, label: "Archive", heading },
      remove: { id: `delete-${projectId}`, label: "Delete", heading },
    },
  } as const;
}

/** Include only actions that an attached row can draw in its current state. */
export function projectControlList(
  state: ProjectListState,
  canOpenEditor: boolean,
): readonly SettingsControl[] {
  if (state.status !== "served") return [];
  const { active, archived } = settingsProjectRows(state);
  return [...active, ...archived].flatMap((project) => {
    const row = projectControls(project);
    return Object.values<SettingsControl>(row.controls).filter(
      (control) => canOpenEditor || row.kind !== "active" || row.controls.editor !== control,
    );
  });
}
