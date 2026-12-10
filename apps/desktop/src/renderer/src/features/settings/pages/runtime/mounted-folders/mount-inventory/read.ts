// The mount inventory: one list of a session's mounts, each with its path and its two
// health axes, composed from two calls the caller supplies.
//
// The workspace list is the only call that names mount ids, and each workspace carries its
// mount; the inventory is the distinct ids it names, every one read for its path and health, at
// most `MOUNT_INVENTORY_READ_CAP` at once. The two axes are never collapsed, and nothing here
// polls.
//
// It re-reads on focus and on reconnect (both bound in `MountedFolderList`) and on the
// session events below, taken from the session store the window already has open rather
// than a second subscription. Without a store it refreshes on focus alone.
//
// A rejected workspace list rejects the whole read, and `PushDrivenRead` settles it as the read's
// failed state. A rejected mount read fails that mount alone: the rows that loaded stand, and the
// app reads the inventory again by itself on the retry waits (`ReadRetries`) until the failed
// mounts load or its retries are spent.

import type { RepoMountReadResponse, RepoMountRequest } from "@ai-sidekicks/contracts/repo/folders";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import type {
  WorkspaceListRequest,
  WorkspaceListResponse,
} from "@ai-sidekicks/contracts/repo/workspace";

import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { type ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { refusalWords } from "#renderer/lib/code-words.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { MOUNT_INVENTORY_READ_CAP } from "./caps.js";
import { type Clock } from "#renderer/lib/clock.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { abandonedReadRefusal } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import { MOUNT_HEALTH_EVENT_KIND } from "#renderer/store/session/standing-events.js";
import { type SessionStore } from "#renderer/store/session/store.js";

/** Names this read in a refusal, so a failure says which read failed. */
const MOUNT_INVENTORY_ORIGIN = "mount-inventory";

/** The call that lists a session's workspaces, each naming the mount it belongs to. */
export type WorkspaceListCall = (
  request: WorkspaceListRequest,
  signal: AbortSignal,
) => Promise<WorkspaceListResponse>;

/** The call that answers one mount's path and health. */
export type MountReadCall = (
  request: RepoMountRequest,
  signal: AbortSignal,
) => Promise<RepoMountReadResponse>;

/** The two calls the inventory is composed from. */
export interface MountInventoryCalls {
  readonly workspaceList: WorkspaceListCall;
  readonly mountRead: MountReadCall;
}

/**
 * Every session event kind that can change what this list says.
 *
 * The `workspace.*` lifecycle kinds change which mounts the workspace list names; a run
 * ending re-probes the worktree it executed in, so health moves at those four run kinds, and
 * the daemon's own re-probe says when a mount's health moved. A run beginning changes neither
 * axis. Typed as the contract's own census, so a kind the daemon never sends fails to compile.
 */
const MOUNT_AFFECTING_EVENT_KINDS: readonly SessionEventType[] = [
  "workspace.preparing",
  "workspace.prepared",
  "workspace.rootLost",
  "workspace.archived",
  "agent.run.completed",
  "agent.run.failed",
  "agent.run.interrupted",
  "agent.run.stopped",
  MOUNT_HEALTH_EVENT_KIND,
];

/** What one inventory read answers. */
export interface MountInventory {
  /** The mounts that were read, in the order {@link distinctMountIds} gives. */
  readonly readings: readonly RepoMountReadResponse[];
  /** The mounts whose read failed, or `undefined` when every mount was read. */
  readonly unreadMounts: UnreadMounts | undefined;
}

/** The mounts one inventory read could not open, and where the app's own re-reads stand. */
export interface UnreadMounts {
  readonly count: number;
  /** The words of the one cause every failed read gives, or `undefined` where none is known. */
  readonly cause: string | undefined;
  /** The first failed read's refusal, which the line carries and the diagnostic capture records. */
  readonly refusal: ExtendedRefusal;
  /** `retrying` while the app reads them again by itself, `spent` once its retries ran out. */
  readonly retryStanding: RetryStanding;
}

/** The read `Folders this computer can reach` is built on, with its refresh already bound. */
export type MountInventoryRead = PushDrivenRead<MountInventory>;

/**
 * Every mount id the session's workspaces name, once each, in a stable order.
 *
 * Sorted so two reads of an unchanged session give the same row order: the workspace list's
 * order moves when an unrelated workspace is created.
 */
export function distinctMountIds(response: WorkspaceListResponse): readonly string[] {
  const seen = new Set<string>();
  for (const workspace of response.workspaces) {
    seen.add(workspace.repoMountId);
  }
  return [...seen].sort();
}

/**
 * Build the inventory read for one session.
 *
 * Constructed by whoever owns its lifetime (a mount effect, never a render body) and
 * disposed with that owner.
 */
export function createMountInventoryRead(options: {
  readonly calls: MountInventoryCalls;
  readonly sessionId: string;
  readonly clock: Clock;
  /**
   * The retained session's store, where this window has one open.
   *
   * `undefined` is a real answer, not a defect: settings can open with no session. It
   * costs this read its push signal and nothing else.
   */
  readonly sessionStore: SessionStore | undefined;
}): MountInventoryRead {
  const { calls, sessionId, clock, sessionStore } = options;
  // The timed re-reads of mounts that failed. A read where every mount loaded clears them.
  const unreadMountRetries = new ReadRetries(clock);
  const inventoryRead: MountInventoryRead = new PushDrivenRead<MountInventory>({
    clock,
    origin: MOUNT_INVENTORY_ORIGIN,
    read: async (signal: AbortSignal) => {
      const results = await readMountInventory(calls, sessionId, signal);
      // A round a newer one superseded notes nothing, so it arms no re-read.
      if (isReadAbandoned(signal)) {
        raiseAbandonedInventoryRead();
      }
      if (results.failures.length === 0) {
        unreadMountRetries.noteRead();
        return { readings: results.readings, unreadMounts: undefined };
      }
      const retryStanding = unreadMountRetries.noteFailed(() => {
        inventoryRead.refresh("timed-retry");
      });
      return {
        readings: results.readings,
        unreadMounts: unreadMountsOf(results.failures, retryStanding),
      };
    },
    // One re-read per burst: the signal goes to the read's `RefreshScheduler`, which
    // debounces with an absolute deadline, so a run ending three worktrees at once costs one
    // inventory read. `PushDrivenRead` releases its subscription when it is disposed, which is
    // terminal, so the release also drops a timed re-read still armed.
    subscribe: (onChangeSignal) => {
      const unsubscribe =
        sessionStore === undefined
          ? noSessionStoreOpen()
          : subscribeToSessionEventKinds(sessionStore, MOUNT_AFFECTING_EVENT_KINDS, onChangeSignal);
      return () => {
        unreadMountRetries.cancel();
        unsubscribe();
      };
    },
  });
  return inventoryRead;
}

/**
 * The fan-out read: the workspace list, then every mount it names, at most
 * `MOUNT_INVENTORY_READ_CAP` reads at once. It answers the mounts read and the refusals of those
 * whose read rejected, each a failure of that mount alone; a rejected workspace list rejects the
 * whole read.
 *
 * The signal reaches every call and is read again between them, so a page that has left
 * cancels calls in flight and an abort in either gap stops the fan-out. Exported so both
 * checkpoints are drivable at their own boundary.
 */
export async function readMountInventory(
  calls: MountInventoryCalls,
  sessionId: string,
  signal: AbortSignal,
): Promise<{
  readonly readings: readonly RepoMountReadResponse[];
  readonly failures: readonly ExtendedRefusal[];
}> {
  const workspaces = await calls.workspaceList({ sessionId: heldIdAsWireId(sessionId) }, signal);
  if (isReadAbandoned(signal)) {
    raiseAbandonedInventoryRead();
  }
  const mountIds = distinctMountIds(workspaces);
  const outcomes: MountReadOutcome[] = [];
  let nextIndex = 0;
  // Each worker takes the next unread mount until none is left or the page has gone, so no more
  // than the cap are in flight and every slot keeps the order the ids were sorted in.
  const readNextMounts = async (): Promise<void> => {
    while (nextIndex < mountIds.length && !isReadAbandoned(signal)) {
      const index = nextIndex;
      nextIndex += 1;
      const repoMountId = mountIds[index]!;
      try {
        outcomes[index] = {
          reading: await calls.mountRead({ repoMountId: heldIdAsWireId(repoMountId) }, signal),
        };
      } catch (error) {
        outcomes[index] = { refusal: coerceToRefusal(error, MOUNT_INVENTORY_ORIGIN) };
      }
    }
  };
  await Promise.all(
    Array.from({ length: Math.min(MOUNT_INVENTORY_READ_CAP, mountIds.length) }, readNextMounts),
  );
  if (isReadAbandoned(signal)) {
    raiseAbandonedInventoryRead();
  }
  const readings: RepoMountReadResponse[] = [];
  const failures: ExtendedRefusal[] = [];
  for (const outcome of outcomes) {
    if ("reading" in outcome) {
      readings.push(outcome.reading);
    } else {
      failures.push(outcome.refusal);
    }
  }
  return { readings, failures };
}

/** One mount read's outcome: its answer, or the refusal it failed with. */
type MountReadOutcome =
  | { readonly reading: RepoMountReadResponse }
  | { readonly refusal: ExtendedRefusal };

/** The failed mounts as the list's line reads them, the cause named only where all share it. */
function unreadMountsOf(
  failures: readonly ExtendedRefusal[],
  retryStanding: RetryStanding,
): UnreadMounts {
  const causes = new Set(failures.map((failure) => refusalWords(failure.code, failure.reason)));
  const [onlyCause] = causes.size === 1 ? [...causes] : [undefined];
  return { count: failures.length, cause: onlyCause, refusal: failures[0]!, retryStanding };
}

/**
 * Stop the read where nobody is waiting for the mounts any more.
 *
 * Raised rather than returned: `PushDrivenRead` sees its own round's signal aborted
 * and reports nothing, where an empty inventory would be a reading never taken.
 */
function raiseAbandonedInventoryRead(): never {
  throw new RefusalError(abandonedReadRefusal());
}

/** The subscribe for a window with no session store open: nothing to bind, nothing to release. */
function noSessionStoreOpen(): Unsubscribe {
  return () => undefined;
}
