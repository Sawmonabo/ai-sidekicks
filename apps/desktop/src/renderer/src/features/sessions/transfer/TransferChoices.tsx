import { useMemo, useState } from "react";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  SessionTransferMode,
  SessionTransferStartRequest,
} from "@ai-sidekicks/contracts/session/transfer";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { transferFailure, useTransferAction } from "./hooks/useTransferAction.js";
import { TransferSelection } from "./TransferSelection.js";

/** Re-read after either choice changes. A returning chat can have a different place from a copy. */
export function TransferChoices({
  sessionId,
  source,
  destinations,
  close,
}: {
  readonly sessionId: SessionId;
  readonly source: MachineEntry;
  readonly destinations: readonly MachineEntry[];
  readonly close: () => void;
}): React.JSX.Element {
  const actions = useSessionActions();
  const { bridge } = actions;
  const action = useTransferAction(sessionId);
  const clock = useClock();
  const [mode, setMode] = useState<SessionTransferMode>("move");
  const [chosen, setChosen] = useState(() =>
    destinations.length === 1 ? destinations[0]?.machineId : undefined,
  );
  const machine = destinations.find((entry) => entry.machineId === chosen);
  const target =
    source.remoteControl && machine?.remoteControl && machine.reachable
      ? machine.machineId
      : undefined;
  const read = useMemo(
    () =>
      target
        ? (signal: AbortSignal) =>
            callDaemon(
              bridge,
              "session.transfer.preview",
              { sessionId, machineId: target, mode },
              { signal },
            )
        : undefined,
    [bridge, sessionId, target, mode],
  );
  const { reply, retry, refresh } = useDaemonRead(read);
  const preview = reply?.status === "served" ? reply.value : undefined;
  const current = useLatestRef({ actions, preview });
  function confirm(request: SessionTransferStartRequest): void {
    void action.perform(mode, request.transferId, async (active) => {
      const store = actions.sessionStoreRegistry.peek(sessionId);
      const refusal = await store?.composerRequests.flushDraft();
      if (refusal) return { status: "refused", refusal };
      const latest = current.current;
      if (!active() || latest.preview !== preview || latest.actions.edit !== actions.edit)
        return undefined;
      if (!actions.edit || !latest.actions.canApplyEdit(actions.edit)) {
        return {
          status: "refused",
          refusal: refuse(
            "sessions",
            "session-input-pending",
            "Check the connection and try again",
          ),
        };
      }
      if (store?.hasTemporaryInput()) {
        return {
          status: "refused",
          refusal: refuse("sessions", "session-input-pending", "Check unsaved input and try again"),
        };
      }
      return callDaemon(bridge, "session.transfer.start", request);
    });
  }
  return (
    <fieldset
      className="meridian-session-transfer__choices"
      disabled={action.busy}
      onChange={action.clearFailure}
    >
      <div className="meridian-session-transfer__line" role="radiogroup" aria-label="Transfer">
        <label>
          <input
            type="radio"
            name="transfer-mode"
            checked={mode === "move"}
            onChange={() => setMode("move")}
          />{" "}
          Move
        </label>
        <label>
          <input
            type="radio"
            name="transfer-mode"
            checked={mode === "copy"}
            onChange={() => setMode("copy")}
          />{" "}
          Copy
        </label>
      </div>
      <span className="meridian-dialog__description">
        {mode === "move"
          ? "Keep the same session and make it read-only here"
          : "Create an independent session and keep working here"}
      </span>
      <div className="meridian-session-transfer__field">
        <span className="meridian-form__label">From</span>
        <span>{source.name}</span>
      </div>
      <label className="meridian-session-transfer__field">
        <span className="meridian-form__label">To</span>
        <select
          className="meridian-form__input"
          value={machine?.machineId ?? ""}
          onChange={(event) =>
            setChosen(
              destinations.find((entry) => entry.machineId === event.currentTarget.value)
                ?.machineId,
            )
          }
        >
          <option value="" disabled>
            Choose computer…
          </option>
          {destinations.map((entry) => (
            <option key={entry.machineId} value={entry.machineId}>
              {entry.name}
            </option>
          ))}
        </select>
      </label>
      {!source.remoteControl ? (
        <span className="meridian-form__blocked">Turn on Remote Control on {source.name}</span>
      ) : (
        machine &&
        (!machine.remoteControl ? (
          <span className="meridian-form__blocked">Turn on Remote Control on {machine.name}</span>
        ) : !machine.reachable ? (
          <span className="meridian-form__blocked">
            {machine.name} is offline · Reconnect it to continue
          </span>
        ) : reply?.status === "refused" ? (
          <InlineRefusal
            isQuiet
            code={reply.refusal.code}
            detail={transferFailure("check " + machine.name, reply.refusal)}
            onTryAgain={retry}
          />
        ) : !preview ? (
          <LoadingNotice clock={clock} title="Checking destination…" placement="inline" />
        ) : (
          <TransferSelection
            key={preview.transferId}
            sessionId={sessionId}
            confirm={confirm}
            failure={action.failure}
            machine={machine}
            source={source}
            mode={mode}
            preview={preview}
            close={close}
            refresh={() => {
              action.clearFailure();
              refresh();
            }}
          />
        ))
      )}
      {(!machine || !preview) && (
        <div className="meridian-dialog__actions">
          <button type="button" className="meridian-clickable-word" onClick={close}>
            Cancel
          </button>
        </div>
      )}
    </fieldset>
  );
}
