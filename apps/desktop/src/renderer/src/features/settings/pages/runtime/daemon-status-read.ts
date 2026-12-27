import type { DaemonStatusReadResponse } from "@ai-sidekicks/contracts/daemon/status";
import type { Clock } from "#renderer/lib/clock.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";

/** The daemon verbs the Runtime page drives. */
export interface DaemonOperations {
  readonly readStatus: (signal: AbortSignal) => Promise<DaemonStatusReadResponse>;
  readonly stop?: () => Promise<unknown>;
  readonly restart?: () => Promise<unknown>;
}

/** The current status, including where a refused read stands on its retries. */
export type DaemonStatusReading = PushDrivenReadState<DaemonStatusReadResponse>;

/** The page supplies the supervisor and control signals. Status has no separate subscription. */
export function daemonStatusRead(
  operations: DaemonOperations,
  clock: Clock,
): PushDrivenRead<DaemonStatusReadResponse> {
  return new PushDrivenRead({
    clock,
    origin: "daemon-status",
    read: operations.readStatus,
    subscribe: () => () => undefined,
    shouldRetryFailedReads: true,
  });
}
