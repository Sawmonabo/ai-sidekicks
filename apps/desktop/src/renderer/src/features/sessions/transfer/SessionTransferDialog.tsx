import { Dialog } from "@base-ui/react/dialog";
import { useContext, useState } from "react";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionTransferId } from "@ai-sidekicks/contracts/session/transfer";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { canStartTransfer, listedSessionOf } from "#renderer/store/session/directory/state.js";
import { SessionActionsContext, useSessionActions } from "../hooks/useSessionActions.js";
import { useTransferMachines } from "./hooks/useTransferMachines.js";
import { useTransferIntent } from "./hooks/useTransferIntent.js";
import { useTransferStatus } from "./hooks/useTransferStatus.js";
import { TransferChoices } from "./TransferChoices.js";
import { canStartAnother, transferReadFailure, TransferProgress } from "./TransferProgress.js";
import "./SessionTransferDialog.css";

/** A single dialog for both menus, even when the selected row isn't the open conversation. */
export function SessionTransferDialog(): React.JSX.Element | null {
  const actions = useContext(SessionActionsContext);
  const { directory } = useAttention();
  const edit = actions?.edit;
  if (!actions || edit?.kind !== "transfer") return null;
  const row = listedSessionOf(directory, edit.sessionId, "lastListed");
  if (!row) return null;
  return (
    <TransferSession
      key={row.sessionId}
      row={row}
      close={() => actions.setEdit((current) => (current === edit ? undefined : current))}
    />
  );
}

function TransferSession({
  row,
  close,
}: {
  readonly row: SessionListEntry;
  readonly close: () => void;
}): React.JSX.Element {
  const { bridge } = useSessionActions();
  const clock = useClock();
  const { source, destinations } = useTransferMachines(bridge);
  const { status, operation, machine, failure, retry } = useTransferStatus(
    bridge,
    row.sessionId,
    destinations,
  );
  const choices = useTransferIntent(bridge, row.sessionId, destinations);
  const [previous, setPrevious] = useState<SessionTransferId>();
  const showing =
    operation && (operation.transferId !== previous || !canStartAnother(operation) || row.frozen);
  const canChoose = canStartTransfer(row) && source && destinations.length > 0;
  const choosing = status && !failure && !showing && canChoose;
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <OverlayDialogPopup
        backdropClassName="meridian-dialog__backdrop"
        className="meridian-dialog meridian-session-transfer"
      >
        <Dialog.Title className="meridian-dialog__title">Move or copy session</Dialog.Title>
        <Dialog.Description className="meridian-dialog__description">
          {sessionDisplayTitleOf(row).text}
        </Dialog.Description>
        {failure ? (
          <InlineRefusal
            isQuiet
            code={failure.refusal.code}
            detail={transferReadFailure(operation, machine)}
            onTryAgain={retry}
          />
        ) : !status ? (
          <LoadingNotice clock={clock} title="Loading transfer…" placement="inline" />
        ) : showing && operation ? (
          <div className="meridian-session-transfer__line">
            <TransferProgress
              key={operation.transferId}
              operation={operation}
              close={close}
              machine={machine}
            />
            {canStartAnother(operation) && canChoose && (
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() => setPrevious(operation.transferId)}
              >
                {operation.phase === "complete" ? "Move or copy again…" : "Review choices…"}
              </button>
            )}
          </div>
        ) : !canStartTransfer(row) ? (
          <span>Read-only here</span>
        ) : choosing && source ? (
          <TransferChoices
            choices={choices}
            sessionId={row.sessionId}
            source={source}
            destinations={destinations}
            close={close}
          />
        ) : (
          <span>Link another computer in Devices</span>
        )}
        {!choosing && (
          <div className="meridian-dialog__actions">
            <Dialog.Close className="meridian-clickable-word">Close</Dialog.Close>
          </div>
        )}
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}
