import { RestorePrompt } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import { useRestorePrompt } from "#renderer/services/daemon/session/hooks/useRestorePrompt.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** A rollback can remove its triggering row or snapshot while its reply is in flight. */
export function UndoReceipt({
  session,
}: {
  readonly session: SessionStore;
}): React.JSX.Element | null {
  const { prompt } = useRestorePrompt(session, undefined);
  return prompt === undefined ? null : (
    <div className="meridian-session-screen__status">
      <RestorePrompt {...prompt} />
    </div>
  );
}
