import type { RepoMountReadResponse } from "@ai-sidekicks/contracts/repo/folders";
import type { WorkspaceListEntry } from "@ai-sidekicks/contracts/repo/workspace";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { FilePathRef } from "#shared/preload-api.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { pickWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useWindowTriggeredRead,
  type AlwaysOpenWindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Follow the current working folder, including moves since the pane first opened. */
export function useInspectedWorkspace(
  session: SessionStore,
): AlwaysOpenWindowTriggeredReadHold<InspectedWorkspace | undefined> {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  return useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    sessionId,
    () =>
      new PushDrivenRead<InspectedWorkspace | undefined>({
        clock,
        origin: "inspected-workspace",
        shouldRetryFailedReads: true,
        read: async (signal) => {
          const listed = await callDaemon(bridge, "workspace.list", { sessionId }, { signal });
          if (listed.status === "refused") throw new RefusalError(listed.refusal);
          const workspace = pickWorkspace(listed.value.workspaces);
          if (!workspace) return undefined;
          const mount = unwrapDaemonReply(
            await callDaemon(
              bridge,
              "repoMount.read",
              { repoMountId: workspace.repoMountId },
              { signal },
            ),
          );
          const folder = workspace.fsRoot ? listed.fileRefs?.[workspace.fsRoot] : undefined;
          return { workspace, mount, folder };
        },
        subscribe: (refresh) =>
          subscribeToSessionEventKinds(
            session,
            [
              "workspace.preparing",
              "workspace.prepared",
              "workspace.archived",
              "workspace.rootLost",
              "repoMount.health.changed",
              "session.converted",
              "session.sweptToCheckout",
              "worktree.bound",
            ],
            refresh,
          ),
      }),
  );
}

interface InspectedWorkspace {
  readonly workspace: WorkspaceListEntry;
  readonly folder: FilePathRef | undefined;
  readonly mount: RepoMountReadResponse;
}
