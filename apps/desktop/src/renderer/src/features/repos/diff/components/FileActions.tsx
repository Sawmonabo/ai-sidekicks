import { useState } from "react";
import type { FilePathRef } from "#shared/preload-api.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Open only a file the service offered in the active checkout. Display names alone can be copied. */
export function FileActions({
  path,
  sessionId,
  fileRef,
  line,
}: FileActionsProps): React.JSX.Element {
  const bridge = usePlatformBridge();
  const copy = useClipboardCopy({ text: path });
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);

  async function open(): Promise<void> {
    setBusy(true);
    setFailed(false);
    try {
      let grant = fileRef;
      if (grant === undefined && sessionId !== undefined) {
        const reply = await callDaemon(bridge, "transcript.path.resolve", {
          sessionId: heldIdAsWireId(sessionId),
          paths: [path],
          literal: true,
          offer: true,
        });
        if (reply.status === "served") {
          const absolute = reply.value.paths[0]?.file?.openPath;
          if (absolute !== undefined) grant = reply.fileRefs?.[absolute];
        }
      }
      if (grant === undefined) {
        setFailed(true);
        return;
      }
      await bridge.native.openInEditor(grant, line);
    } catch {
      setFailed(true);
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      {(fileRef !== undefined || sessionId !== undefined) && (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={busy}
          onClick={() => void open()}
        >
          {failed ? "Couldn't open in editor · Try again" : "Open in editor"}
        </button>
      )}
      <CopyButton clipboardCopy={copy} label="Copy path" />
    </>
  );
}

interface FileActionsProps {
  readonly path: string;
  readonly sessionId?: string | undefined;
  readonly fileRef?: FilePathRef | undefined;
  readonly line?: number | undefined;
}
