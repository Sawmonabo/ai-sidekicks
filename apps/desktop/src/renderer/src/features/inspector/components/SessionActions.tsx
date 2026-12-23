import { useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { FilePathRef } from "#shared/preload-api.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { REVEAL_WORDS } from "#renderer/lib/reveal-words.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** The editor and file explorer take the current workspace's folder token, never a raw path. */
export function SessionActions({
  sessionId,
  frameStore,
  attach,
  folder,
}: {
  readonly sessionId: SessionId;
  readonly frameStore: WindowStore;
  readonly attach: React.JSX.Element | null;
  readonly folder: FilePathRef | undefined;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const [failure, setFailure] = useState<string>();
  const [busy, setBusy] = useState(false);
  async function open(reveal: boolean): Promise<void> {
    if (!folder) return;
    setBusy(true);
    setFailure(undefined);
    try {
      if (reveal) await bridge.native.revealInFileExplorer(folder);
      else await bridge.native.openInEditor(folder);
    } catch (error) {
      setFailure(
        refusedActWords("open folder", coerceToRefusal(error, "inspector", "folder-not-opened")),
      );
    } finally {
      setBusy(false);
    }
  }
  return (
    <section aria-label="Actions">
      <h3>Actions</h3>
      {attach ?? (
        <>
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={busy || !folder}
            onClick={() => void open(false)}
          >
            Open in editor
          </button>
          <button
            className="meridian-clickable-word"
            type="button"
            onClick={() =>
              frameStore.paneOpenRequests.request({ sessionId, address: { kind: "terminal" } })
            }
          >
            Open in terminal
          </button>
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={busy || !folder}
            onClick={() => void open(true)}
          >
            {REVEAL_WORDS[bridge.app.platform]}
          </button>
          {failure ? <AnnouncedLine element="div" politeness="assertive" words={failure} /> : null}
        </>
      )}
    </section>
  );
}
