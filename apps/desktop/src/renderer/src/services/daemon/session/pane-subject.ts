import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { GitDiffReadRequest } from "@ai-sidekicks/contracts/git/local";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { WORKFLOW_RUN_NOT_FOUND_CODE } from "@ai-sidekicks/contracts/workflow/run/failures";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { canRestoreSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { readComparison } from "./comparison.js";
import { callDaemon } from "../reply.js";
import { followShellList } from "../terminal/list.js";
import { heldIdAsWireId } from "../wire/identifiers.js";
import { readCloudTaskDiff } from "./cloud-task-diff.js";
import { sessionDirectoryFeedFor } from "./list-feed.js";
import { currentPreview, watchPreview } from "./preview.js";
import { hasReviewChanges, restoredComparison } from "./review-opening.js";

/** Wait for one authoritative answer about a saved address or cancellation. */
export function watchPaneSubject(
  bridge: PlatformBridge,
  store: UiStateStore,
  clock: Clock,
  id: string,
  address: BlockPaneAddress,
  decide: (present: boolean, review?: RestoredReview) => void,
): Unsubscribe {
  const sessionId = heldIdAsWireId<SessionId>(id);
  const directory = sessionDirectoryFeedFor(bridge);
  const scope = new ReadScope();
  let nextRound = scope.openRound();
  let release: Unsubscribe | undefined;
  let unsubscribe: Unsubscribe | undefined;
  let checking: (() => boolean) | undefined;
  const disconnect = bridge.transportReconnect.subscribe(check);
  function stop(): void {
    if (scope.isAbandoned) return;
    scope.abandon();
    disconnect();
    unsubscribe?.();
    unsubscribe = undefined;
    release?.();
    release = undefined;
  }
  function check(): void {
    if (scope.isAbandoned) return;
    const state = sessionDirectoryFeeds.stateOf(directory);
    const connection = bridge.transportReconnect.connection;
    if (release && (checking?.() === false || state.status !== "served")) {
      release();
      release = undefined;
      // Cancel content reads even while the replacement directory is still paging.
      nextRound = scope.openRound();
    }
    if (state.status !== "served" || state.isCurrent?.() === false) return;
    const entry = listedSessionOf(state, id);
    if (!canRestoreSession(entry)) {
      stop();
      decide(false);
      return;
    }
    if (release) return;
    checking = state.isCurrent;
    const round = nextRound;
    const answer = (present: boolean | RestoredReview): void => {
      if (
        state.isCurrent?.() === false ||
        connection !== bridge.transportReconnect.connection ||
        bridge.transportReconnect.reachability === "unreachable" ||
        sessionDirectoryFeeds.stateOf(directory).status !== "served"
      )
        return;
      round.settle(() => {
        if (typeof present !== "boolean") present.keepGit?.();
        stop();
        if (typeof present === "boolean") decide(present);
        else decide(true, present);
      });
    };
    const close = followSubject(bridge, store, clock, sessionId, address, round.signal, answer);
    // Shared catalogs may answer synchronously during subscribe.
    if (round.isCurrent) release = close;
    else close();
  }
  unsubscribe = sessionDirectoryFeeds.watch(directory, check);
  if (scope.isAbandoned) unsubscribe();
  else check();
  return stop;
}

function followSubject(
  bridge: PlatformBridge,
  store: UiStateStore,
  clock: Clock,
  sessionId: SessionId,
  address: BlockPaneAddress,
  signal: AbortSignal,
  answer: (present: boolean | RestoredReview) => void,
): Unsubscribe {
  switch (address.kind) {
    case "agents":
    case "inspector":
      answer(true);
      break;
    case "terminal":
      return followShellList(bridge, sessionId, (frame) => {
        if (frame.kind === "list")
          answer(frame.terminals.some((shell) => shell.status.state === "running"));
      });
    case "browser": {
      const read = (): void => {
        const { pages, servers } = currentPreview(bridge, sessionId);
        if (pages?.pages.length || servers?.length) answer(true);
        else if (pages && servers) answer(false);
      };
      const stop = watchPreview(bridge, sessionId, read);
      read();
      return stop;
    }
    case "file":
    case "diff":
      void hasContent(bridge, store, clock, sessionId, address.entity, signal).then(
        (present) => {
          if (present !== undefined) answer(present);
        },
        (failure: unknown) => recordRejectedRequest("pane-subject", "read-failed", failure),
      );
  }
  return () => undefined;
}

/** A refusal is not an empty result. Reads that fail stay pending for reconnect. */
async function hasContent(
  bridge: PlatformBridge,
  store: UiStateStore,
  clock: Clock,
  sessionId: SessionId,
  entity: Extract<BlockPaneAddress, { kind: "diff" }>["entity"],
  signal: AbortSignal,
): Promise<boolean | RestoredReview | undefined> {
  switch (entity.kind) {
    case "artifact": {
      const reply = await callDaemon(
        bridge,
        "artifact.read",
        {
          artifactId: heldIdAsWireId<ArtifactId>(entity.id),
          payloadSelection: { kind: "none" },
        },
        { signal },
      );
      if (reply.status === "served") return reply.value.manifest.sessionId === sessionId;
      return reply.refusal.code === "artifact.notFound" ? false : undefined;
    }
    case "cloud-task": {
      const reply = await readCloudTaskDiff(bridge, sessionId, entity, signal);
      if (!reply) return false;
      if (reply.status === "served") {
        if (!reply.value.diff.trim()) return false;
        const connection = bridge.transportReconnect.connection;
        let held: typeof reply.value | undefined = reply.value;
        return {
          takeCloud: (current, id, task) => {
            const value = held;
            held = undefined;
            return current === connection &&
              id === sessionId &&
              task.id === entity.id &&
              task.attempt === entity.attempt
              ? value
              : undefined;
          },
        };
      }
      switch (reply.refusal.code) {
        case "cloud.task.attemptMissing":
        case "cloud.task.notFound":
        case "transcript.row.notFound":
          return false;
        default:
          return undefined;
      }
    }
    case "workflow-run": {
      const comparison: GitDiffReadRequest = {
        sessionId,
        scope: "workflowRun",
        workflowRunId: heldIdAsWireId(entity.id),
        from: entity.from,
        to: entity.to,
      };
      const reply = await readComparison(bridge, comparison, signal);
      if (reply.status === "served")
        return restoredComparison(bridge.transportReconnect.connection, comparison, reply);
      return reply.refusal.code === WORKFLOW_RUN_NOT_FOUND_CODE ? false : undefined;
    }
    case "workspace":
    case "worktree":
      return hasReviewChanges(bridge, store, sessionId, signal, clock);
  }
}
