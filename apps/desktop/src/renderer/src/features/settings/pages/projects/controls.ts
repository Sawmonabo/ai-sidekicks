import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { DistroName } from "@ai-sidekicks/contracts/place";
import { lastProjectListing, type ProjectListState } from "#renderer/store/projects/list.js";
import type { SettingsControl, SettingsControlWith } from "../../types.js";

const DELETE_LABEL = "Delete";
const REMOVE_LABEL = "Remove";

/** The controls inside an attached project's disclosure. */
export type ActiveProjectControls = Readonly<{
  setup: Required<SettingsControl> & { readonly id: ProjectListEntry["projectId"] };
  files: SettingsControlWith<"heading">;
  commands: SettingsControlWith<"heading">;
  timeout: SettingsControlWith<"heading">;
  environment: Required<SettingsControl>;
  branch: SettingsControlWith<"heading">;
  rename: SettingsControlWith<"heading">;
  editor: SettingsControlWith<"heading">;
  archive: SettingsControlWith<"heading">;
  remove: RemovalControl<typeof DELETE_LABEL>;
}>;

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
    hint: "Passed to every process the app starts · Projects can override matching names",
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
export function settingsProjectRows(state: ProjectListState): {
  readonly entries: readonly ProjectListEntry[];
  readonly active: readonly ProjectListEntry[];
  readonly archived: readonly ProjectListEntry[];
} {
  const entries =
    lastProjectListing(state)?.filter((project) => project.repoMountId !== null) ?? [];
  return {
    entries,
    active: entries.filter((project) => project.state === "active"),
    archived: entries.filter((project) => project.state === "archived"),
  };
}

/** Only the project name appears in search. Its stable id addresses each field. */
export function projectControls(project: ProjectListEntry):
  | {
      readonly kind: "removed";
      readonly distro: DistroName;
      readonly controls: { readonly remove: RemovalControl<typeof REMOVE_LABEL> };
    }
  | { readonly kind: "archived"; readonly controls: Pick<ActiveProjectControls, "archive"> }
  | { readonly kind: "active"; readonly controls: ActiveProjectControls } {
  const { projectId, name: heading, place } = project;
  if (project.isDistributionRemoved && typeof place === "object") {
    return {
      kind: "removed",
      distro: place.distro,
      controls: { remove: { id: `remove-${projectId}`, label: REMOVE_LABEL, heading } },
    };
  }
  if (project.state === "archived") {
    return {
      kind: "archived",
      controls: { archive: { id: `unarchive-${projectId}`, label: "Unarchive", heading } },
    };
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
        hint: "Passed to every process this project’s sessions start · Overrides matching names in Every project",
      },
      branch: { id: `branch-${projectId}`, label: "Branch names for this project", heading },
      rename: { id: `rename-${projectId}`, label: "Rename", heading },
      editor: { id: `editor-${projectId}`, label: "Open in editor", heading },
      archive: { id: `archive-${projectId}`, label: "Archive", heading },
      remove: { id: `delete-${projectId}`, label: DELETE_LABEL, heading },
    },
  };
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

type RemovalControl<Label extends string> = SettingsControlWith<"heading"> & {
  readonly label: Label;
};
