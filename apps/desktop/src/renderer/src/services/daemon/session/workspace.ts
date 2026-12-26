// Session panes and folder recovery share the same choice of a ready workspace.

import type { ReviewCheckout, WorkingTreeChange } from "@ai-sidekicks/contracts/repo/git-reads";
import type { WorkspaceListEntry } from "@ai-sidekicks/contracts/repo/workspace";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { WORKING_FOLDER_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { type PaneAddressOf } from "#renderer/routing/panes/address.js";
import { heldIdAsWireId } from "../wire/identifiers.js";
import { callDaemon, type DaemonCallOptions, type DaemonReply } from "../reply.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";

/** What the inspector's act says when the session is bound to no workspace. */
export const NO_INSPECTED_CHECKOUT_SENTENCE = "This session has no workspace to inspect.";

/** The checkout the inspector opens on. */
export type InspectedCheckout = PaneAddressOf<"inspector">["entity"];

/** Both the stored workspace and the disk it resolved to must still agree. */
export function sameCheckout(left: ReviewCheckout, right: ReviewCheckout): boolean {
  return left.workspaceId === right.workspaceId && left.version === right.version;
}

/**
 * Reads the session's workspace: the first one ready, else the first not archived; `undefined`
 * when the session is bound to none. Resolves `served` or `refused` and never rejects.
 */
export async function readSessionWorkspace(
  bridge: PlatformBridge,
  sessionId: string,
  options: DaemonCallOptions = {},
): Promise<DaemonReply<InspectedCheckout | undefined>> {
  const reply = await readWorkspaceEntries(bridge, sessionId, options);
  if (reply.status === "refused") {
    return reply;
  }
  const workspace = pickWorkspace(reply.value);
  return {
    status: "served",
    value: workspace === undefined ? undefined : { kind: "workspace", id: workspace.id },
  };
}

/**
 * Reads the folders the session's workspaces work in: every ready one's, else the one
 * {@link readSessionWorkspace} picks; empty when the session is bound to none or no folder is made
 * yet. Resolves `served` or `refused` and never rejects; `signal` abandons the read.
 */
export async function readSessionFolders(
  bridge: PlatformBridge,
  sessionId: string,
  signal: AbortSignal,
): Promise<DaemonReply<readonly string[]>> {
  const reply = await readWorkspaceEntries(bridge, sessionId, { signal });
  if (reply.status === "refused") {
    return reply;
  }
  const ready = reply.value.filter((candidate) => candidate.state === "ready");
  const picked = pickWorkspace(reply.value);
  const folders = (ready.length > 0 ? ready : picked === undefined ? [] : [picked]).flatMap(
    (workspace) => (workspace.fsRoot === undefined ? [] : [workspace.fsRoot]),
  );
  return { status: "served", value: folders };
}

/** Prefer a ready workspace while a session is moving between folders. */
export function pickWorkspace(
  workspaces: readonly WorkspaceListEntry[],
): WorkspaceListEntry | undefined {
  return (
    workspaces.find((candidate) => candidate.state === "ready") ??
    workspaces.find((candidate) => candidate.state !== "archived")
  );
}

/** Re-read a session's workspace after a binding change, folder loss, conversion or repair. */
export function watchSessionWorkspace(session: SessionStore, refresh: () => void): Unsubscribe {
  return subscribeToSessionEventKinds(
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
  );
}

async function readWorkspaceEntries(
  bridge: PlatformBridge,
  sessionId: string,
  options: DaemonCallOptions = {},
): Promise<DaemonReply<readonly WorkspaceListEntry[]>> {
  const reply = await callDaemon(
    bridge,
    "workspace.list",
    { sessionId: heldIdAsWireId<SessionId>(sessionId) },
    options,
  );
  return reply.status === "refused" ? reply : { status: "served", value: reply.value.workspaces };
}

type FolderNotice = { readonly change: WorkingTreeChange | undefined };
const FOLDER_NOTICES = new HeldValueKey<SharedFeed<FolderNotice, FolderNotice | undefined>>();

/** An acknowledged watch refreshes early reads without marking an unchanged Review stale. */
export function watchWorkingFolder(
  bridge: PlatformBridge,
  session: SessionStore,
  sessionId: SessionId,
  clock: Clock,
  notify: (change: WorkingTreeChange | undefined) => void,
  onMode?: (mode: WorkingTreeChange["mode"] | undefined) => void,
): Unsubscribe {
  const feed = session.heldValues.valueOf(
    FOLDER_NOTICES,
    () =>
      new SharedFeed<FolderNotice, FolderNotice | undefined>(
        (receive) =>
          openReopeningSubscription<WorkingTreeChange | undefined>({
            signal: bridge.transportReconnect,
            subject: WORKING_FOLDER_STREAM,
            clock,
            firstOpenFailure: "refuseAndRetry",
            retries: new ReadRetries(clock),
            open: (deliver, ended) =>
              bridge.daemon.subscribe(WORKING_FOLDER_STREAM, { sessionId }, deliver, ended, () =>
                deliver(undefined),
              ),
            onFrame: (change) => receive({ change }),
          }),
        { initial: undefined, open: () => (_previous, frame) => frame },
      ),
  );
  const release = feed.watch(() => {
    const frame = feed.state?.change;
    onMode?.(frame?.mode);
    if (!frame || frame.changedAt !== undefined) notify(frame);
  });
  // Another reader may already hold this watch. Its mode still applies, its old
  // change doesn't invalidate a comparison opened after the change.
  onMode?.(feed.state?.change?.mode);
  return release;
}
