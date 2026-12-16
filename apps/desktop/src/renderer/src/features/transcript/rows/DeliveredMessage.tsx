import { CloudTaskRow } from "../cloud/CloudTaskRow.js";
import { useState, useSyncExternalStore } from "react";
import { RestorePrompt } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import { useRestorePrompt } from "#renderer/services/daemon/session/hooks/useRestorePrompt.js";
import { sessionRestore } from "#renderer/services/daemon/session/restore.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { cloudTaskLinkOf, projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { ForkPrompt } from "./ForkPrompt.js";
import { MessageRow, type MessageRowProps } from "./MessageRow.js";

/** Actions on a person's delivered message. Its question stays below the words when hover leaves. */
export function DeliveredMessage({
  session,
  ...card
}: MessageRowProps & { readonly session: SessionStore }): React.JSX.Element {
  const { row } = card;
  const restore = sessionRestore(session, usePlatformBridge());
  const prompt = useRestorePrompt(session, row.cursor);
  const [fork, setFork] = useState(false);
  const cloud = cloudTaskLinkOf(projectedPayload(row));
  const queueItem = projectedPayload(row)["queueItemId"];
  const dimmed = useSyncExternalStore(restore.subscribe, () => {
    const current = restore.snapshot();
    const preview = current?.question?.preview;
    return (
      (current?.phase === "asking" || (current?.phase === "restoring" && !current.edit)) &&
      preview !== undefined &&
      preview.undoneTogether.length > 1 &&
      preview.undoneTogether.some((item) => item === queueItem)
    );
  });
  function begin(edit: boolean): void {
    setFork(false);
    card.holdRowInPlace?.();
    void restore.begin(
      {
        location: row.cursor,
        sourceSequence: row.sequence,
        target: { kind: "message", anchorCursor: row.cursor },
        scope: "conversationAndFiles",
      },
      edit,
    );
  }
  return (
    <MessageRow
      {...card}
      isEditing={prompt?.reading.edit === true && prompt.reading.question !== undefined}
      isDimmed={dimmed}
      editControl={
        <>
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => {
              card.holdRowInPlace?.();
              prompt?.onCancel();
              setFork(true);
            }}
          >
            Fork
          </button>
          {cloud === undefined ? (
            <button type="button" className="meridian-clickable-word" onClick={() => begin(true)}>
              Edit
            </button>
          ) : null}
          <button type="button" className="meridian-clickable-word" onClick={() => begin(false)}>
            Undo
          </button>
        </>
      }
      notice={
        <>
          {cloud === undefined ? null : (
            <CloudTaskRow session={session} link={cloud} messageCursor={row.cursor} />
          )}
          {prompt !== undefined ? (
            <RestorePrompt {...prompt} />
          ) : fork ? (
            <ForkPrompt
              sessionId={row.sessionId}
              anchorCursor={row.cursor}
              onCancel={() => setFork(false)}
            />
          ) : null}
        </>
      }
    />
  );
}
