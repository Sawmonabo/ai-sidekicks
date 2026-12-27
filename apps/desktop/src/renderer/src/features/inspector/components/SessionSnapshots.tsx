import { useState } from "react";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import type { SessionSnapshotListResponse } from "@ai-sidekicks/contracts/session/restore";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { RestorePrompt } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useRestorePrompt } from "#renderer/services/daemon/session/hooks/useRestorePrompt.js";
import { sessionRestore } from "#renderer/services/daemon/session/restore.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import "./SessionSnapshots.css";

const SNAPSHOTS = "snapshots";

/** Session checkpoints belong to the current session even when another uses the same folder. */
export function SessionSnapshots({
  session,
}: {
  readonly session: SessionStore;
}): React.JSX.Element {
  const [open, setOpen] = useState(false);
  return (
    <section className="meridian-snapshots">
      <button
        type="button"
        className="meridian-disclosure-trigger"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        Snapshots
      </button>
      {open ? <SnapshotList session={session} /> : null}
    </section>
  );
}

function SnapshotList({ session }: { readonly session: SessionStore }): React.JSX.Element {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const prompt = useRestorePrompt(session, SNAPSHOTS);
  const locked = useConversationLock() !== undefined;
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    SNAPSHOTS,
    () =>
      new PushDrivenRead<SessionSnapshotListResponse>({
        shouldRetryFailedReads: true,
        origin: "session-snapshots",
        clock,
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(
              bridge,
              "session.snapshot.list",
              {
                sessionId: heldIdAsWireId(session.sessionId),
              },
              { signal },
            ),
          ),
        subscribe: (refresh) =>
          subscribeToSessionEventKinds(
            session,
            [
              "agent.queueItem.admitted",
              "agent.turn.started",
              "agent.turn.steered",
              "agent.run.rolledBack",
              "session.restore.completed",
            ],
            refresh,
          ),
      }),
  );
  if (state.kind === "failed") {
    const { code, reason, detail } = state.refusal;
    return (
      <>
        <AnnouncedLine
          element="div"
          politeness="assertive"
          words={refusalCause(code, reason, detail)}
        />
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={() => read.refresh("user-request")}
        >
          Try again
        </button>
      </>
    );
  }
  if (state.kind === "not-loaded") {
    return <LoadingNotice clock={clock} placement="inline" title="Loading…" />;
  }
  if (state.value.snapshots.length === 0) {
    return <div>No snapshots</div>;
  }
  return (
    <ul className="meridian-snapshots__list">
      {state.value.snapshots.map(({ name, snapshotId }) => (
        <li key={snapshotId}>
          <div className="meridian-snapshots__row">
            <HoverLabel text={name} textRole="visible-text">
              <span className="meridian-inspector__name">{name}</span>
            </HoverLabel>
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={locked}
              onClick={() => {
                void sessionRestore(session, bridge).begin({
                  location: SNAPSHOTS,
                  target: { kind: "snapshot", snapshotId },
                  scope: "conversationAndFiles",
                });
              }}
            >
              Restore
            </button>
          </div>
          {prompt?.reading.target.kind === "snapshot" &&
          prompt.reading.target.snapshotId === snapshotId ? (
            <RestorePrompt {...prompt} />
          ) : null}
        </li>
      ))}
    </ul>
  );
}
