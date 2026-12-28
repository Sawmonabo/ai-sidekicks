import { UnsentText } from "#renderer/components/UnsentText/UnsentText.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { useState } from "react";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionTransferId } from "@ai-sidekicks/contracts/session/transfer";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { canInspectTransfer } from "#renderer/store/session/directory/state.js";
import { useOpenSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { useTransferMachines } from "./hooks/useTransferMachines.js";
import { useTransferStatus } from "./hooks/useTransferStatus.js";
import { canStartAnother, transferReadFailure, TransferProgress } from "./TransferProgress.js";

/** Use the working line without displacing controls for running work or approvals. */
export function TransferLine({
  row,
}: {
  readonly row: SessionListEntry;
}): React.JSX.Element | null {
  const { bridge, edit, setEdit, sessionStoreRegistry } = useSessionActions();
  const { destinations } = useTransferMachines(bridge);
  const { sessionId } = row;
  const session = useOpenSessionStore(sessionStoreRegistry, row.frozen ? sessionId : undefined);
  const enabled = canInspectTransfer(row);
  const { status, operation, machine, failure, retry } = useTransferStatus(
    bridge,
    enabled ? sessionId : undefined,
    destinations,
  );
  const [dismissed, dismiss] = useState<SessionTransferId>();
  const shown = operation && operation.phase !== "canceled" && dismissed !== operation.transferId;
  const hidden =
    (!shown && !row.frozen && (!failure || !destinations.length)) ||
    (edit?.kind === "transfer" && edit.sessionId === sessionId);
  return (
    <StandingContent isOpening={!status && !failure}>
      {!hidden && (
        <div className="meridian-session-screen__status meridian-session-transfer__line">
          {failure ? (
            <InlineRefusal
              isQuiet
              code={failure.refusal.code}
              detail={transferReadFailure(operation, machine)}
              onTryAgain={retry}
            />
          ) : operation && shown ? (
            <>
              <TransferProgress
                key={operation.transferId}
                operation={operation}
                machine={machine}
              />
              {operation.phase === "failed" && !row.frozen && (
                <button
                  type="button"
                  className="meridian-clickable-word"
                  onClick={() => setEdit({ kind: "transfer", sessionId })}
                >
                  Review transfer…
                </button>
              )}
              {!row.frozen && canStartAnother(operation) && (
                <HoverLabel text="Dismiss transfer result" textRole="name">
                  <button
                    type="button"
                    className="meridian-disclosure-trigger"
                    onClick={() => dismiss(operation.transferId)}
                  >
                    <Glyph name="close" />
                  </button>
                </HoverLabel>
              )}
            </>
          ) : (
            <span>Read-only here</span>
          )}
          {session && (
            <UnsentText
              words={session.unsentText("copyOnly")}
              edits={temporaryInput(session.heldValues).recovery}
            />
          )}
        </div>
      )}
    </StandingContent>
  );
}
