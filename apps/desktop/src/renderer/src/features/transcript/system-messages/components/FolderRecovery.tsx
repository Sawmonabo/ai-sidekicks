import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { MachineFolderView } from "#renderer/components/MachineFolderPicker/context.js";
import { useContext, useEffect, useState, useSyncExternalStore } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { AttachConfirm } from "#renderer/components/AttachConfirm/AttachConfirm.js";
import type { RefusalFolder } from "#renderer/lib/refusal/extensions.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { useOpenFolder } from "#renderer/services/daemon/hooks/useOpenFolder.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectPendingWorkingFolder } from "#renderer/store/session/selectors.js";
import { readSessionFolders } from "#renderer/services/daemon/session/workspace.js";
import { knownRefusalCause } from "#renderer/lib/code-words.js";
import type { SentMessages } from "#renderer/store/session/sent-messages.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { folderRefusalLine, reattachFolder } from "../reattach.js";

/** Only the failed send that owns this remedy goes away. The draft stays in the box. */
export function FolderRecovery(props: {
  readonly rowKey: string;
  readonly folder: RefusalFolder;
  readonly messages: SentMessages;
  readonly sessionStore: SessionStore | undefined;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const { rowKey, messages, sessionStore } = props;
  const { repoMountId, path, isRepository } = props.folder;
  const destinations = useSessionDestinations();
  const [line, setLine] = useState<string>();
  const [isActing, setIsActing] = useState(false);
  const picker = useContext(MachineFolderView);
  const chooser = useOpenFolder({
    bridge,
    ...(repoMountId === undefined ? {} : { lostMountId: repoMountId }),
    onOpened(destination) {
      switch (destination.kind) {
        case "moved":
          messages.dismiss(rowKey);
          break;
        case "session":
          destinations.openSession(destination.sessionId);
          break;
        case "project":
          destinations.openDraft(destination);
          break;
      }
    },
    onRefused(refusal) {
      setIsActing(true);
      void folderRefusalLine(bridge, refusal, "move").then((cause) => {
        setLine(cause);
        setIsActing(false);
      });
    },
  });
  const isBusy = isActing || chooser.isBusy || chooser.picked !== undefined;

  async function reattach(id: string): Promise<void> {
    setLine(undefined);
    setIsActing(true);
    const failure = await reattachFolder(bridge, id);
    setIsActing(false);
    if (failure === undefined) {
      messages.dismiss(rowKey);
    } else {
      setLine(failure);
    }
  }

  async function move(store: SessionStore, folder: string): Promise<void> {
    setLine(undefined);
    setIsActing(true);
    const result = await callDaemon(bridge, "session.workingFolder.update", {
      sessionId: heldIdAsWireId<SessionId>(store.sessionId),
      path: folder,
    });
    if (result.status === "refused") {
      setLine(await folderRefusalLine(bridge, result.refusal, "move"));
    } else if (result.value.disposition === "applied") {
      messages.dismiss(rowKey);
    } else {
      messages.waitForFolder(rowKey, result.value.path);
    }
    setIsActing(false);
  }

  if (chooser.request && picker) return picker;
  return (
    <>
      {repoMountId !== undefined && isRepository === true ? (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={isBusy}
          onClick={() => {
            void reattach(repoMountId);
          }}
        >
          Re-attach
        </button>
      ) : null}
      {repoMountId === undefined ? null : (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={isBusy}
          ref={chooser.buttonRef}
          onClick={() => {
            setLine(undefined);
            chooser.openFolder();
          }}
        >
          Open folder…
        </button>
      )}
      {path !== undefined && sessionStore !== undefined ? (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={isBusy}
          onClick={() => {
            void move(sessionStore, path);
          }}
        >
          Move to project folder
        </button>
      ) : null}
      {sessionStore === undefined ? null : (
        <PendingMove rowKey={rowKey} sessionStore={sessionStore} />
      )}
      {line === undefined ? null : (
        <AnnouncedLine element="span" words={line} politeness="assertive" />
      )}
      {chooser.picked === undefined ? null : (
        <AttachConfirm
          title={chooser.picked.name}
          action="Attach"
          count={1}
          onCancel={chooser.cancel}
          onConfirm={chooser.confirm}
        />
      )}
    </>
  );
}

// Rows can scroll out and back in while a move waits. Verify the actual root after the
// pending move clears, since a canceled move clears it too.
function PendingMove({
  sessionStore,
  rowKey,
}: {
  readonly sessionStore: SessionStore;
  readonly rowKey: string;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const pending = useSessionStore(sessionStore, selectPendingWorkingFolder);
  const { sentMessages, sessionId } = sessionStore;
  const entries = useSyncExternalStore(sentMessages.subscribe, sentMessages.snapshot);
  const failure = entries.find((entry) => entry.key === rowKey);
  const path = failure?.kind === "failed" ? failure.pendingFolder : undefined;
  const [error, setError] = useState<string>();
  useEffect(() => {
    setError(undefined);
    if (path === undefined || pending !== undefined) {
      return undefined;
    }
    const request = new AbortController();
    void readSessionFolders(bridge, sessionId, request.signal).then((reply) => {
      if (request.signal.aborted) {
        return;
      }
      if (reply.status === "refused") {
        const cause = knownRefusalCause(reply.refusal.code, reply.refusal.reason);
        setError(cause === undefined ? "Couldn't move" : `Couldn't move · ${cause}`);
      } else if (reply.value.includes(path)) {
        sentMessages.dismiss(rowKey);
      }
    });
    return () => request.abort();
  }, [bridge, sessionId, sentMessages, path, pending, rowKey]);
  return error === undefined ? null : (
    <AnnouncedLine element="span" words={error} politeness="assertive" />
  );
}
