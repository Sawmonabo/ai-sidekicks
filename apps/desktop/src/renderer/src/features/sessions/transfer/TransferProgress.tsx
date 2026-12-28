import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { SessionTransferProgress } from "@ai-sidekicks/contracts/session/transfer";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { formatByteQuantity } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { canOpenSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { useTransferAction } from "./hooks/useTransferAction.js";
import { useTransferMachines } from "./hooks/useTransferMachines.js";

/** Report durable progress only. Cancel and retry address the exact operation on screen. */
export function TransferProgress({
  operation,
  machine,
  close,
}: {
  readonly operation: SessionTransferProgress;
  readonly machine: MachineEntry | undefined;
  readonly close?: () => void;
}): React.JSX.Element {
  const { bridge, frameStore, isDirectoryCurrent } = useSessionActions();
  const { directory } = useAttention();
  const { source } = useTransferMachines(bridge);
  const {
    transferId,
    sessionId,
    destinationSessionId,
    canCancel,
    canRetry,
    verifiedBytes,
    totalBytes,
    phase,
  } = operation;
  const action = useTransferAction(sessionId);
  const label = machine?.name ?? "the receiving computer";
  const ready = phase === "complete";
  const destination = { kind: "session", sessionId: destinationSessionId } as const;
  // A move receipt can arrive before the same session's frozen row. Only a distinct
  // destination listed here (a copy moved back) independently confirms an owner.
  const here =
    ready && destinationSessionId !== sessionId && isDirectoryCurrent()
      ? listedSessionOf(directory, destinationSessionId)
      : undefined;
  const owner = here && !here.frozen && canOpenSession(here) ? source?.name : undefined;
  return (
    <>
      <AnnouncedLine
        element="span"
        politeness={phase === "failed" || canRetry ? "assertive" : "polite"}
        words={progressWords(operation, label)}
      />
      {phase === "sending" && totalBytes > 0 && (
        <span>
          {formatByteQuantity(verifiedBytes).text} of {formatByteQuantity(totalBytes).text}
        </span>
      )}
      {!ready && phase !== "canceled" && action.failure && (
        <InlineRefusal isQuiet code="transfer-failed" detail={action.failure} />
      )}
      {canCancel && (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={action.busy}
          onClick={() =>
            void action.perform("cancel", transferId, () =>
              callDaemon(bridge, "session.transfer.cancel", { transferId }),
            )
          }
        >
          Cancel {operation.mode}
        </button>
      )}
      {canRetry && (
        <TryAgainButton
          word="Retry"
          disabled={action.busy}
          onPress={() =>
            void action.perform("retry", transferId, () =>
              callDaemon(bridge, "session.transfer.retry", { transferId }),
            )
          }
        />
      )}
      {ready &&
        (!bridge.machines ? (
          <span>Check linked computers in Devices</span>
        ) : (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => {
              close?.();
              // A later move can have taken the same address to a third computer.
              bridge.machines?.openAddress(destination, () => frameStore.navigate(destination));
            }}
          >
            {owner ? `Open on ${owner}` : "Open session"}
          </button>
        ))}
    </>
  );
}

/** A completed move stays read-only until the service reports a return. */
export function canStartAnother(operation: SessionTransferProgress): boolean {
  return (
    operation.phase === "canceled" ||
    operation.phase === "failed" ||
    (operation.phase === "complete" && operation.mode === "copy")
  );
}

/** A disconnected reader can still display the last step without offering stale actions. */
export function transferReadFailure(
  operation: SessionTransferProgress | undefined,
  machine: MachineEntry | undefined,
): string {
  return operation
    ? "Couldn't refresh · Last update · " +
        progressWords(operation, machine?.name ?? "the receiving computer")
    : "Couldn't load transfer progress";
}

function progressWords(operation: SessionTransferProgress, name: string): string {
  const { mode, phase, reason } = operation;
  const title = mode === "move" ? "Move" : "Copy";
  if (reason)
    return phase === "failed"
      ? `Couldn't ${mode} to ${name} · ${reason}`
      : `${title} to ${name} · ${reason}`;
  switch (phase) {
    case "waiting":
      return `${title} to ${name} after current work`;
    case "preparing":
      return `Preparing to ${mode} to ${name}…`;
    case "sending":
      return `Sending to ${name}…`;
    case "checking":
      return `Checking on ${name}…`;
    case "opening":
      return `Opening on ${name}…`;
    case "complete":
      return mode === "move" ? `Moved to ${name} · Read-only here` : `Session copied to ${name}`;
    case "failed":
      return `Couldn't ${mode} to ${name}`;
    case "canceled":
      return `${title} canceled`;
  }
}
