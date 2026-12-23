import { useState } from "react";
import type { DaemonBackupReadResponse } from "@ai-sidekicks/contracts/daemon/backup";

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
  const [feedFailure, setFeedFailure] = useState<Refusal>();
  const { state, read } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    isConnected ? JSON.stringify([folder, attempt]) : undefined,
    () =>
      isConnected
        ? new PushDrivenRead<DaemonBackupReadResponse>({
            clock,
            origin: "backups",
            read: async (signal) =>
              unwrapDaemonReply(await callDaemon(bridge, "daemon.backup.read", {}, { signal })),
            subscribe: (refresh) =>
              openReopeningSubscription({
                signal: bridge.transportReconnect,
                subject: BACKUP_NOTICE_STREAM,
                open: (deliver, onEnded) =>
                  bridge.daemon.subscribe(BACKUP_NOTICE_STREAM, {}, deliver, onEnded),
                onFrame: () => {
                  setFeedFailure(undefined);
                  refresh();
                },
                onReopenRefusal: setFeedFailure,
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
  readonly feedFailure: Refusal | undefined;
  readonly readAgain: () => void;
  readonly reopen: () => void;
}
