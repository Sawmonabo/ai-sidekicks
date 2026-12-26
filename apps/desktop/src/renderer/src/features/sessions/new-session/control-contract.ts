import type { ProjectDestination, ProjectFolder } from "#renderer/services/daemon/folder.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { SessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";

/** A recent project or the project of a folder the person just attached. */
export type NewSessionProject = ProjectDestination;

/** The picker opens a draft or the chat that already owns a selected folder. */
export interface NewSessionControlProps {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly recentProjects: {
    readonly entries: readonly ProjectFolder[];
    readonly isCurrent: () => boolean;
  };
  readonly destinations: Pick<SessionDestinations, "openClone" | "openSession" | "openDraft">;
}
