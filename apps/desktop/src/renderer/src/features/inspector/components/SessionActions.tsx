import { useState } from "react";
import type { RuntimeBindingId } from "@ai-sidekicks/contracts/provider/driver/runtime-binding";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { FilePathRef } from "#shared/preload-api.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** The editor and file explorer take the current workspace's folder token, never a raw path. */
export function SessionActions({
  sessionId,
  frameStore,
  attach,
  folder,
  resumeBindingId,
  canContinue,
}: {
  readonly resumeBindingId: RuntimeBindingId | undefined;
  readonly canContinue: () => boolean;
  readonly sessionId: SessionId;
  readonly frameStore: WindowStore;
  readonly attach: React.JSX.Element | null;
  readonly folder: FilePathRef | undefined;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const [failure, setFailure] = useState<string>();
  const [opening, setOpening] = useState<"folder" | "conversation">();
  const busy = opening !== undefined;
  const continuation = useReadScope(frameStore, sessionId);
  async function resume(control: HTMLButtonElement): Promise<void> {
    if (busy || !resumeBindingId || !canContinue()) return;
    const round = continuation.openRound();
    setOpening("conversation");
    setFailure(undefined);
    const reply = await callDaemon(bridge, "terminal.open", {
      sessionId,
      resumeBindingId,
      clientIdempotencyKey: crypto.randomUUID(),
    });
    round.settle(() => {
      setOpening(undefined);
      if (reply.status === "refused") {
        setFailure(refusedActWords("continue in Claude Code", reply.refusal));
        return;
      }
      // The list follows every open. Raise this tab only if the original press still owns focus.
      if (!control.isConnected || control.ownerDocument.activeElement !== control) return;
      frameStore.paneOpenRequests.showTerminal(sessionId, reply.value.terminalId);
    });
  }
  async function open(action: (folder: FilePathRef) => Promise<unknown>): Promise<void> {
    if (!folder) return;
    setOpening("folder");
    setFailure(undefined);
    try {
      await action(folder);
    } catch (error) {
      setFailure(
        refusedActWords("open folder", coerceToRefusal(error, "inspector", "folder-not-opened")),
      );
    } finally {
      setOpening(undefined);
    }
  }
  const { openInEditor, revealInFileExplorer } = bridge.native;
  return (
    <section aria-label="Actions">
      <h3>Actions</h3>
      {attach ?? (
        <>
          {openInEditor && (
            <button
              className="meridian-clickable-word"
              type="button"
              disabled={busy || !folder}
              onClick={() => void open(openInEditor)}
            >
              Open in editor
            </button>
          )}
          <button
            className="meridian-clickable-word"
            type="button"
            onClick={() =>
              frameStore.paneOpenRequests.request({ sessionId, address: { kind: "terminal" } })
            }
          >
            Open in terminal
          </button>
          {(resumeBindingId !== undefined || opening === "conversation") && (
            <button
              className="meridian-clickable-word"
              type="button"
              aria-disabled={busy}
              onClick={(event) => void resume(event.currentTarget)}
            >
              Continue in Claude Code
            </button>
          )}
          {revealInFileExplorer && (
            <button
              className="meridian-clickable-word"
              type="button"
              disabled={busy || !folder}
              onClick={() => void open(revealInFileExplorer)}
            >
              {bridge.app.hostWords.reveal}
            </button>
          )}
          {failure ? <AnnouncedLine element="div" politeness="assertive" words={failure} /> : null}
        </>
      )}
    </section>
  );
}
