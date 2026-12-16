import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canUseProjectFolder, projectFolderLabel } from "#renderer/store/projects/list.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Projects usable as a run's repository, from the window's shared list. */
export function RepositoryField(props: {
  readonly bridge: PlatformBridge;
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly label?: string;
}): React.JSX.Element {
  const projects = useProjectList(projectListFeedFor(props.bridge));
  const choices = projects.status === "served" ? projects.projects.filter(canUseProjectFolder) : [];
  return (
    <label>
      {props.label ?? "Repository"}
      <select
        value={props.value}
        disabled={projects.status === "reading"}
        onChange={(event) => {
          props.onChange(event.target.value);
        }}
      >
        <option value="">None</option>
        {props.value !== "" && !choices.some((row) => row.projectId === props.value) && (
          <option value={props.value} disabled>
            Unavailable project
          </option>
        )}
        {choices.map((project) => (
          <option key={project.projectId} value={project.projectId}>
            {projectFolderLabel(project)}
          </option>
        ))}
      </select>
      {projects.status === "failed" && <small role="alert">Couldn’t load projects</small>}
    </label>
  );
}
