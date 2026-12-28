import type { GitDiffSummaryResponse } from "@ai-sidekicks/contracts/git/local";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { Clock } from "#renderer/lib/clock.js";
import { settleUnlessAbandoned } from "#renderer/lib/reads/scope.js";
import type { RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  type ReadTriggerTarget,
} from "#renderer/store/reads/triggers.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { BridgeFeeds } from "../bridge-feeds.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

const summaries = new BridgeFeeds(() => new Map<string, WorkingChanges>());

/** The live summary, shared only by readers asking for the same detail. */
export function workingChangesFor(
  bridge: PlatformBridge,
  sessionId: SessionId,
  includePaths: boolean,
): WorkingChanges | undefined {
  return summaries.feedFor(bridge).get(summaryKey(sessionId, includePaths));
}

/** Keep one read across the header and a simultaneous restore, including its scheduled refresh. */
export function watchWorkingChanges(
  bridge: PlatformBridge,
  sessionId: SessionId,
  includePaths: boolean,
  clock: Clock,
  notify: () => void,
): Unsubscribe {
  const held = summaries.feedFor(bridge);
  const key = summaryKey(sessionId, includePaths);
  const changes = held.get(key) ?? new WorkingChanges(bridge, sessionId, includePaths, clock);
  held.set(key, changes);
  const release = changes.watch(notify);
  return () => {
    release();
    if (changes.read.isDisposed && held.get(key) === changes) held.delete(key);
  };
}

/** A failed or old count cannot decide whether to restore Review. Wait for a current answer. */
export async function hasWorkingChanges(
  bridge: PlatformBridge,
  sessionId: SessionId,
  clock: Clock,
  signal: AbortSignal,
): Promise<boolean | undefined> {
  if (signal.aborted) return;
  const ready = Promise.withResolvers<boolean>();
  const check = (): void => {
    const summary = workingChangesFor(bridge, sessionId, false)?.current;
    if (summary) ready.resolve(summary.files > 0);
  };
  const release = watchWorkingChanges(bridge, sessionId, false, clock, check);
  try {
    check();
    const result = await settleUnlessAbandoned(ready.promise, signal);
    return result.status === "settled" ? result.value : undefined;
  } finally {
    release();
  }
}

function summaryKey(sessionId: SessionId, includePaths: boolean): string {
  return includePaths ? `paths:${sessionId}` : `counts:${sessionId}`;
}

class WorkingChanges implements ReadTriggerTarget {
  public readonly triggeringEventKinds: ReadTriggerTarget["triggeringEventKinds"] =
    NO_TRIGGERING_EVENT_KINDS;
  public readonly read: PushDrivenRead<GitDiffSummaryResponse>;
  readonly #bridge: PlatformBridge;
  #readers = 0;
  #generation = 0;
  #served: { connection: symbol; generation: number; value: GitDiffSummaryResponse } | undefined;

  public constructor(
    bridge: PlatformBridge,
    sessionId: SessionId,
    includePaths: boolean,
    clock: Clock,
  ) {
    this.#bridge = bridge;
    this.read = new PushDrivenRead<GitDiffSummaryResponse>({
      clock,
      origin: "review-summary",
      shouldRetryFailedReads: true,
      read: async (signal) => {
        const request = {
          connection: bridge.transportReconnect.connection,
          generation: this.#generation,
        };
        const value = unwrapDaemonReply(
          await callDaemon(bridge, "git.diff.summary", { sessionId, includePaths }, { signal }),
        );
        this.#served = { ...request, value };
        return value;
      },
      subscribe: () => () => undefined,
    });
  }

  public get current(): GitDiffSummaryResponse | undefined {
    const state = this.read.state;
    return state.kind === "loaded" &&
      this.#served?.generation === this.#generation &&
      this.#served.value === state.value &&
      this.#served.connection === this.#bridge.transportReconnect.connection
      ? state.value
      : undefined;
  }

  public requestRead(reason: RefreshReason): void {
    if (reason === "subscribe") this.read.start();
    else {
      this.#generation++;
      this.read.refresh(reason);
    }
  }

  public watch(notify: () => void): Unsubscribe {
    this.#readers++;
    const stop = this.read.onChange(notify);
    this.read.start();
    return () => {
      stop();
      if (--this.#readers === 0) this.read.dispose();
    };
  }
}
