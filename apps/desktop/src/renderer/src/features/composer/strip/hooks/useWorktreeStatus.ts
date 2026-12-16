// The worktree popover's read of the project's checkout and trees, `worktree.status.read`, made
// at each opening, on a change to the project's live runs and after removal or retry. While the
// pending move goes to a folder no landed read names, the trees are read with the popover closed
// too, since the chip names that folder; otherwise a read still out when the popover closes is
// abandoned, so nothing is read while the popover is closed and nothing pends. The newest read
// that landed is kept while a later one is out, so the chip's names hold across a re-read.

import { useCallback, useEffect, useRef, useState } from "react";

import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorktreeStatusReadResponse } from "@ai-sidekicks/contracts/worktree/lifecycle";

import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { RefreshScheduler } from "#renderer/lib/reads/refresh/scheduler.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { folderNameIn } from "../worktrees.js";

/** Where the read stands. */
export type WorktreeStatusReading =
  | { readonly kind: "loading" }
  | { readonly kind: "loaded"; readonly status: WorktreeStatusReadResponse }
  | { readonly kind: "failed"; readonly canRetry: boolean };

/** When the trees are read: at each opening, and while no read names a pending move's folder. */
export interface WorktreeStatusAsk {
  readonly isOpen: boolean;
  /** How many times the popover has opened, counted where it opens; each opening reads afresh. */
  readonly openingCount: number;
  /** The folder the session's pending move goes to, `undefined` with none waiting. */
  readonly pendingPath: string | undefined;
}

/** The read, the newest one that landed, and the act that reads again. */
export interface WorktreeStatusBinding {
  readonly reading: WorktreeStatusReading;
  /** The newest read that landed, kept while a later one is out, so the chip keeps its names. */
  readonly lastStatus: WorktreeStatusReadResponse | undefined;
  readonly readAgain: () => void;
}

/** Read `project`'s trees for `sessionId` as `ask` says. */
export function useWorktreeStatus(
  bridge: PlatformBridge,
  project: Pick<ProjectListEntry, "projectId" | "folderPath" | "activeRunsDigest">,
  sessionId: SessionId,
  clock: Clock,
  ask: WorktreeStatusAsk,
): WorktreeStatusBinding {
  const [{ reading, lastStatus }, setReadState] = useState<WorktreeStatusReadState>(UNREAD);
  const [attempt, setAttempt] = useState(0);
  const scheduler = useRef<RefreshScheduler | undefined>(undefined);
  const { projectId, activeRunsDigest } = project;
  const { isOpen, openingCount, pendingPath } = ask;
  // A folder the newest landed read does not name waits on a read; one still out names nothing.
  const isPendingFolderUnnamed =
    pendingPath !== undefined &&
    (lastStatus === undefined || folderNameIn(lastStatus, project, pendingPath) === undefined);
  const isReadWanted = isOpen || isPendingFolderUnnamed;
  useEffect(() => {
    if (!isReadWanted) {
      return undefined;
    }
    const retries = new ReadRetries(clock);
    const reads = new RefreshScheduler({
      clock,
      perform: async (_reasons, { signal }) => {
        const reply = await callDaemon(
          bridge,
          "worktree.status.read",
          { projectId, sessionId },
          { signal },
        );
        if (signal.aborted) {
          return;
        }
        if (reply.status === "refused") {
          const standing = retries.noteFailed(() => {
            reads.request("timed-retry");
          });
          setReadState((current) => ({
            ...current,
            reading: { kind: "failed", canRetry: standing === "spent" },
          }));
          return;
        }
        retries.noteRead();
        setReadState({ reading: { kind: "loaded", status: reply.value }, lastStatus: reply.value });
      },
    });
    scheduler.current = reads;
    setReadState((current) => ({ ...current, reading: LOADING }));
    reads.request("subscribe");
    return () => {
      scheduler.current = undefined;
      retries.cancel();
      reads.dispose();
    };
  }, [bridge, projectId, sessionId, clock, isReadWanted, openingCount, attempt]);
  // The project feed already follows every run in every checkout. A burst needs one read.
  useEffect(() => {
    if (isOpen) {
      scheduler.current?.request("terminal-event");
    }
  }, [isOpen, activeRunsDigest]);
  const readAgain = useCallback(() => {
    setAttempt((count) => count + 1);
  }, []);
  return { reading, lastStatus, readAgain };
}

/** Where the read stands, beside the newest read that landed. */
interface WorktreeStatusReadState {
  readonly reading: WorktreeStatusReading;
  readonly lastStatus: WorktreeStatusReadResponse | undefined;
}

const LOADING: WorktreeStatusReading = { kind: "loading" };
const UNREAD: WorktreeStatusReadState = { reading: LOADING, lastStatus: undefined };
