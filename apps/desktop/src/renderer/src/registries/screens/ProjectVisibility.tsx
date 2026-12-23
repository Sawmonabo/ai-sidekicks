import type { ProjectProviderVisibility } from "@ai-sidekicks/contracts/agent/definition";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { placedPath } from "#renderer/lib/place.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectFolderLabel, projectLists } from "#renderer/store/projects/list.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";

/** Show where a project's own settings differ from the provider account's default. */
export function ProjectVisibility({
  exceptions,
}: {
  readonly exceptions: readonly ProjectProviderVisibility[] | undefined;
}): React.JSX.Element | null {
  return exceptions?.length ? <ProjectExceptions exceptions={exceptions} /> : null;
}

function ProjectExceptions({
  exceptions,
}: {
  readonly exceptions: readonly ProjectProviderVisibility[];
}): React.JSX.Element | null {
  const sections = useProviderSections();
  const feed = projectListFeedFor(usePlatformBridge());
  const projects = useProjectList(feed);
  if (projects.status === "reading") return null;
  if (projects.status === "failed") {
    return (
      <CatalogFailure
        words="Couldn't load projects"
        retry={projects.retryStanding === "spent" ? () => projectLists.reread(feed) : undefined}
      />
    );
  }
  return (
    <>
      {exceptions.map(({ provider, projectId, disabled }) => {
        const project = projects.projects.find((entry) => entry.projectId === projectId);
        if (!project) return null;
        return (
          <span key={structuralKey([provider, projectId])}>
            {disabled ? "Off" : "On"} in {placedPath(projectFolderLabel(project), project.place)}
            {" · "}
            {providerNameOf(sections, provider)}
          </span>
        );
      })}
    </>
  );
}
