import type { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import type { CommandFolder } from "#renderer/registries/commands/definition.js";
import type { FrameCommand } from "#renderer/registries/commands/when-clause/vocabulary.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  canUseProjectFolder,
  projectLists,
  projectOfSession,
} from "#renderer/store/projects/list.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { REPOS_FEATURE_OWNER } from "./owner.js";

/** The active plain folder from the same live lists as the strip. Opening the palette does no I/O. */
export function plainSessionFolder(
  bridge: PlatformBridge,
  sessionId: string,
): CommandFolder | undefined {
  const directory = sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge));
  const projects = projectLists.stateOf(projectListFeedFor(bridge));
  const project = projectOfSession(projects, listedSessionOf(directory, sessionId));
  if (
    project?.vcsType !== "none" ||
    project.repoMountId === null ||
    !canUseProjectFolder(project)
  ) {
    return undefined;
  }
  return { bridge, sessionId, repoMountId: project.repoMountId, folderPath: project.folderPath };
}

/** Offer Git initialization only for a plain folder in the session on screen. */
export function registerReposCommands(registry: CommandContributionRegistry): void {
  const initializing = new Set<CommandFolder["repoMountId"]>();
  const command: FrameCommand = {
    id: "repos.initializeGit",
    title: "Initialize Git",
    group: "Projects",
    when: "canInitializeGit",
    takesChord: false,
    run: async (folder) => {
      if (folder === undefined || initializing.has(folder.repoMountId)) {
        return;
      }
      const { bridge, sessionId, repoMountId, folderPath } = folder;
      // A move or a .git created while the palette was open retires this offer.
      const current = plainSessionFolder(bridge, sessionId);
      if (current?.repoMountId !== repoMountId || current.folderPath !== folderPath) {
        return;
      }
      initializing.add(repoMountId);
      try {
        unwrapDaemonReply(await callDaemon(bridge, "repoMount.git.initialize", { repoMountId }));
      } finally {
        initializing.delete(repoMountId);
      }
    },
  };
  registry.contribute({ owner: REPOS_FEATURE_OWNER, commands: [command], keyBindings: [] });
}
