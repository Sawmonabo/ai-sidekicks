import { useRef, useState } from "react";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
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
  const { perform } = useSessionActions();
  const status = useRef<HTMLDivElement>(null);
  const [refusal, setRefusal] = useState<Refusal>();
  const [isDeleting, setDeleting] = useState(false);
  const [isPending, setPending] = useState(false);
  const locale = useClockLocale();
  function recover(method: "session.recovery.delete" | "session.recovery.continue"): void {
    const dispatched = perform(method, { sessionId: row.sessionId }, (answer) => {
      if (!status.current) return false;
      setPending(false);
      setRefusal(answer);
      return true;
    });
    if (dispatched) setPending(true);
  }
  return (
    <div ref={status} className="meridian-session-screen__status">
      {isDeleting ? (
        <>
          {sessionDeletionQuestion(row)}
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={isPending}
            onClick={() => {
              setRefusal(undefined);
              setDeleting(false);
            }}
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
            onClick={() => recover("session.recovery.continue")}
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
          if (isDeleting) recover("session.recovery.delete");
          else {
            setRefusal(undefined);
            setDeleting(true);
          }
        }}
      >
        Delete session
      </button>
      {refusal ? <InlineRefusal {...refusal} attempt={refusal} isQuiet /> : null}
    </div>
  );
}
