import { useState } from "react";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { sessionDeletionQuestion } from "../rows/lifecycle.js";
import { useSessionActions } from "../hooks/useSessionActions.js";

/** A damaged session stays read-only until the daemon makes its readable prefix current. */
export function SessionRecovery({
  row,
  damage,
}: {
  readonly row: SessionListEntry;
  readonly damage: NonNullable<SessionListEntry["historyDamage"]>;
}): React.JSX.Element {
  const { bridge, frameStore } = useSessionActions();
  const [isDeleting, setDeleting] = useState(false);
  const [isPending, setPending] = useState(false);
  const locale = useClockLocale();
  async function recover(
    method: "session.recovery.delete" | "session.recovery.continue",
  ): Promise<void> {
    setPending(true);
    const reply = await callDaemon(bridge, method, { sessionId: row.sessionId });
    setPending(false);
    if (reply.status === "refused") frameStore.raiseRefusalBanner(reply.refusal);
  }
  return (
    <div className="meridian-session-screen__status">
      {isDeleting ? (
        <>
          {sessionDeletionQuestion(row)}
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={isPending}
            onClick={() => setDeleting(false)}
          >
            Cancel
          </button>
        </>
      ) : damage.state === "damaged" ? (
        "Damaged"
      ) : (
        <>
          History after {formatZonedDateTime(damage.lastAppliedAt, locale)} is damaged. This session
          shows everything up to it.
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={isPending}
            onClick={() => void recover("session.recovery.continue")}
          >
            Continue from here
          </button>
        </>
      )}
      <button
        className="meridian-clickable-word"
        type="button"
        disabled={isPending}
        onClick={(event) => {
          if (event.detail > 1) return;
          if (isDeleting) void recover("session.recovery.delete");
          else setDeleting(true);
        }}
      >
        Delete session
      </button>
    </div>
  );
}
