import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectLists } from "#renderer/store/projects/list.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import type { ProjectListReading } from "../components/ProjectListStatus.js";

/** Shared live projects and the directory that names their running sessions. */
export function useSettingsProjects(bridge: PlatformBridge): {
  readonly projects: ProjectListReading;
  readonly sessionDirectory: SessionDirectoryState;
} {
  const feed = projectListFeedFor(bridge);
  const sessionDirectory = useSessionDirectory(sessionDirectoryFeedFor(bridge));
  return {
    projects: { state: useProjectList(feed), readAgain: () => projectLists.reread(feed) },
    sessionDirectory,
  };
}
