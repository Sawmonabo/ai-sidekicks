import { useState } from "react";
import type { DaemonBackupReadResponse } from "@ai-sidekicks/contracts/daemon/backup";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { BACKUP_NOTICE_STREAM } from "#shared/daemon/streams.js";

/** Read the current folder again after each recorded run, including after a gap in delivery. */
export function useBackups(
  bridge: PlatformBridge,
  isConnected: boolean,
  folder: string | null,
): BackupReading {
  const clock = useClock();
  const [attempt, setAttempt] = useState(0);
  const key = isConnected ? JSON.stringify([folder, attempt]) : undefined;
  const { value: feedFailure, publish } = useSubjectScopedState<BackupReading["feedFailure"]>(
    bridge,
    key,
    () => undefined,
  );
  const [retries] = useState(() => new ReadRetries(clock));
  const { state, read } = useWindowTriggeredRead(bridge.transportReconnect, bridge, key, () =>
    isConnected
      ? new PushDrivenRead<DaemonBackupReadResponse>({
          clock,
          origin: "backups",
          shouldRetryFailedReads: true,
          isPartlyFailed: (value) => value.location.status === "unavailable",
          read: async (signal) =>
            unwrapDaemonReply(await callDaemon(bridge, "daemon.backup.read", {}, { signal })),
          subscribe: (refresh) =>
            openReopeningSubscription({
              signal: bridge.transportReconnect,
              subject: BACKUP_NOTICE_STREAM,
              open: (deliver, onEnded) =>
                bridge.daemon.subscribe(BACKUP_NOTICE_STREAM, {}, deliver, onEnded),
              onFrame: () => {
                publish(undefined);
                refresh();
              },
              firstOpenFailure: "refuseAndRetry",
              retries,
              onReopenRefusal: (refusal) =>
                publish(
                  refusal === undefined ? undefined : { refusal, standing: retries.standing },
                ),
              clock,
            }),
        })
      : undefined,
  );
  return {
    state,
    feedFailure: isConnected ? feedFailure : undefined,
    readAgain: () => read?.refresh("user-request"),
    reopen: () => setAttempt((ordinal) => ordinal + 1),
  };
}

interface BackupReading {
  readonly state: PushDrivenReadState<DaemonBackupReadResponse>;
  readonly feedFailure:
    | {
        readonly refusal: Refusal;
        readonly standing: RetryStanding | undefined;
      }
    | undefined;
  readonly readAgain: () => void;
  readonly reopen: () => void;
}
