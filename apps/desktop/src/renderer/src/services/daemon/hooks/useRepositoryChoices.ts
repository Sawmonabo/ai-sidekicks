import { useMemo } from "react";
import type { RepositoryChoices } from "#renderer/components/RepositoryField/RepositoryField.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canUseProjectFolder, projectFolderLabel } from "#renderer/store/projects/list.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { projectListFeedFor } from "../project-list.js";

/** Follow usable folders only while the screen asks for a repository. */
export function useRepositoryChoices(bridge: PlatformBridge, canRead = true): RepositoryChoices {
  const projects = useProjectList(projectListFeedFor(bridge), canRead);
  return useMemo(
    () => ({
      options:
        canRead && projects.status === "served"
          ? projects.projects.filter(canUseProjectFolder).map((project) => ({
              projectId: project.projectId,
              label: projectFolderLabel(project),
            }))
          : [],
      isReading: projects.status === "reading",
      hasFailed: projects.status === "failed",
    }),
    [canRead, projects],
  );
}
