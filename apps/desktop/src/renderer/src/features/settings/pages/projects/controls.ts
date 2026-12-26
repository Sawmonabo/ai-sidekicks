import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SettingsControl } from "../../types.js";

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

/** The setup card and its project share the address used by the worktree flow. */
export function projectSetupControl(project: ProjectListEntry): SettingsControl {
  return {
    id: project.projectId,
    label: "After creating a worktree",
    heading: project.name,
    hint: "These never ask for approval.",
  };
}
