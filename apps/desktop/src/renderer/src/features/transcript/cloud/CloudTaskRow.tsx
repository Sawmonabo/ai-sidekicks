import { useContext, useState } from "react";
import type { CloudTaskLink, CloudWork } from "@ai-sidekicks/contracts/cloud";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { RestorePrompt } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useRestorePrompt } from "#renderer/services/daemon/session/hooks/useRestorePrompt.js";
import { sessionRestore } from "#renderer/services/daemon/session/restore.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useSharedFeedsState } from "#renderer/store/hooks/useSharedFeedsState.js";
import { CloudTasksContext, cloudTaskFeeds } from "./CloudTasksProvider.js";
import "./CloudTaskRow.css";

const STATE: Readonly<Record<CloudWork["state"], string>> = {
  pending: "Pending",
  ready: "Ready",
  applied: "Applied",
  error: "Failed",
  submitted: "Submitted",
};

/** Provider state and actions stay below the message that started this work across restarts. */
export function CloudTaskRow({
  link,
  session,
  messageCursor,
}: {
  readonly link: Extract<CloudTaskLink, { readonly taskId: string }>;
  readonly messageCursor: string;
  readonly session: SessionStore;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const destinations = useSessionDestinations();
  const context = useContext(CloudTasksContext);
  const { taskId } = link;
  if (context === undefined) {
    throw new Error("A cloud task needs its transcript to open the diff.");
  }
  const { tasks, refusal } = useSharedFeedsState(cloudTaskFeeds, context.feed);
  const view = tasks.get(taskId);
  const task = view?.task;
  const location = `bringBack:${taskId}`;
  const prompt = useRestorePrompt(session, location);
  const locked = useConversationLock() !== undefined;
  const [attempt, setAttempt] = useState(1);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<{
    readonly revision: string | undefined;
    readonly message: string;
    readonly patchAttempt?: number;
  }>();
  const applied = task?.kind === "task" ? task.bringBack : null;
  const checkpoint =
    applied === null || applied.outcome === "error" ? undefined : applied.snapshotId;
  // Claiming a patch advances the revision before the merge. Its refusal remains
  // relevant until a result commits, including after recovery, or another attempt is chosen.
  if (
    failure !== undefined &&
    (failure.patchAttempt === undefined
      ? failure.revision !== view?.revision
      : checkpoint !== undefined || failure.patchAttempt !== attempt)
  ) {
    setFailure(undefined);
  }
  const canApply = view?.canBringBack === true && refusal === undefined;
  const ready = task?.state === "ready" && view?.canReadDiff === true && refusal === undefined;
  const url = task?.url ?? link.submission?.url;
  const unavailable =
    refusal === undefined ? undefined : refusalCause(refusal.code, undefined, refusal.detail);
  const words =
    applied?.outcome === "partial"
      ? `Brought back in part · ${formatCount(applied.skippedPaths.length)} skipped · ${formatCount(applied.conflictingPaths.length)} in conflict`
      : task === undefined
        ? "Cloud task"
        : `Cloud task · ${applied?.outcome === "applied" ? STATE.applied : STATE[task.state]}`;

  async function apply(): Promise<void> {
    if (!canApply || busy || locked || view === undefined) {
      return;
    }
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "cloud.task.apply", {
      target: { taskId, ...(task?.kind === "task" ? { attempt } : {}) },
      revision: view.revision,
    });
    setBusy(false);
    const source = {
      revision: view.revision,
      ...(task?.kind === "task" ? { patchAttempt: attempt } : {}),
    };
    if (reply.status === "refused") {
      const { code, reason, detail } = reply.refusal;
      setFailure({ ...source, message: refusalCause(code, reason, detail) });
    } else if (reply.value.kind === "session") {
      destinations.openSession(reply.value.sessionId);
    } else if (reply.value.bringBack.outcome === "error") {
      setFailure({ ...source, message: reply.value.bringBack.message });
    }
  }

  const error =
    failure?.message ??
    unavailable ??
    (applied?.outcome === "error"
      ? applied.message
      : task?.state === "error"
        ? task.errorMessage
        : undefined);
  return (
    <div className="meridian-cloud-task" aria-busy={busy}>
      <div className="meridian-cloud-task__line">
        <AnnouncedLine element="span" words={words} politeness="polite" />
        {url === undefined ? null : (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => {
              void bridge.native
                .openExternal(url)
                .catch(() =>
                  setFailure({ revision: view?.revision, message: "Couldn't open the task page" }),
                );
            }}
          >
            Open on {new URL(url).hostname}
          </button>
        )}
      </div>
      {applied?.outcome !== "partial" ? null : (
        <ul>
          {applied.skippedPaths.map((path) => (
            <li key={path}>{path} · Skipped</li>
          ))}
          {applied.conflictingPaths.map((path) => (
            <li key={path}>{path} · In conflict</li>
          ))}
        </ul>
      )}
      {error == null ? null : <AnnouncedLine element="div" words={error} politeness="assertive" />}
      <div className="meridian-cloud-task__line">
        {ready && task.attempts > 1 ? (
          <select
            aria-label="Attempt"
            value={attempt}
            disabled={busy}
            onChange={(event) => setAttempt(Number(event.currentTarget.value))}
          >
            {Array.from({ length: task.attempts }, (_, index) => (
              <option key={index + 1} value={index + 1}>
                Attempt {formatCount(index + 1)} of {formatCount(task.attempts)}
              </option>
            ))}
          </select>
        ) : null}
        {ready ? (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() =>
              context.window.paneOpenRequests.request({
                sessionId: session.sessionId,
                address: {
                  kind: "diff",
                  entity: { kind: "cloud-task", id: messageCursor, attempt },
                },
              })
            }
          >
            Show diff
          </button>
        ) : null}
        {canApply ? (
          <button
            type="button"
            disabled={busy || locked}
            className="meridian-clickable-word"
            onClick={() => {
              void apply();
            }}
          >
            Bring back
          </button>
        ) : null}
        {checkpoint === undefined ? null : (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={locked}
            onClick={() => {
              void sessionRestore(session, bridge).begin({
                location,
                target: { kind: "bringBack", snapshotId: checkpoint },
                scope: "files",
              });
            }}
          >
            Undo bring back
          </button>
        )}
      </div>
      {prompt === undefined ? null : <RestorePrompt {...prompt} />}
    </div>
  );
}
