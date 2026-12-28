import { useLayoutEffect, useRef, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionTransferId,
  SessionTransferMode,
  SessionTransferStatus,
} from "@ai-sidekicks/contracts/session/transfer";
import { failedActWords, refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { answerLost, callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useSessionActions } from "../../hooks/useSessionActions.js";

/** Keep one outstanding press per session across its dialog, working line and detached panes. */
export function useTransferAction(sessionId: SessionId): {
  readonly busy: boolean;
  readonly failure: string | undefined;
  readonly perform: PerformTransfer;
  readonly clearFailure: () => void;
} {
  const { bridge, frameStore, isDirectoryCurrent } = useSessionActions();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const perform: PerformTransfer = async (press, transferId, invoke) => {
    const starting = press === "move" || press === "copy";
    const act = press + (starting ? " session" : " transfer");
    if (starting && !isDirectoryCurrent()) {
      setFailure(failedActWords(act, "Not connected"));
      return;
    }
    const claim = frameStore.toasts.pendingActs(sessionId).claim(bridge, "session.transfer");
    if (!claim) return;
    setBusy(true);
    setFailure(undefined);
    try {
      const reply = await invoke(() => mounted.current && claim.isCurrent);
      if (!reply || reply.status === "served") return;
      let words = transferFailure(act, reply.refusal);
      if (answerLost(reply)) {
        const check = await callDaemon(bridge, "session.transfer.status", {
          sessionId,
          transferId,
        });
        if (check.status === "served" && check.value.operation?.transferId === transferId) {
          // Follow the operation again instead of reissuing a mutation with uncertain delivery.
          if (
            starting ||
            (press === "retry" && !check.value.operation.canRetry) ||
            check.value.operation.phase === "complete" ||
            check.value.operation.phase === "canceled"
          )
            return;
          words = "Connection lost · Check transfer progress";
        }
      }
      if (!claim.isCurrent) return;
      if (mounted.current) setFailure(words);
      else frameStore.showFailure(words, sessionId);
    } finally {
      claim.release();
      if (mounted.current) setBusy(false);
    }
  };
  return { busy, failure, perform, clearFailure: () => setFailure(undefined) };
}

/** These controls receive a short, actionable reason for a refused selection. */
export function transferFailure(act: string, refusal: ExtendedRefusal): string {
  return refusal.code === "session.changeRefused" || refusal.code === "session-input-pending"
    ? failedActWords(act, refusal.detail)
    : refusedActWords(act, refusal);
}

type PerformTransfer = (
  press: SessionTransferMode | "retry" | "cancel",
  transferId: SessionTransferId,
  invoke: (active: () => boolean) => Promise<DaemonReply<SessionTransferStatus> | undefined>,
) => Promise<void>;
