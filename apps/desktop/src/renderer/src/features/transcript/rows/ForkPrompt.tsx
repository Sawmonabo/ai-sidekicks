import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { isHTMLElement } from "@floating-ui/utils/dom";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useViewDismissal } from "#renderer/hooks/useViewDismissal.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import type {
  SessionForkPreviewRequest,
  SessionForkPreviewResponse,
} from "@ai-sidekicks/contracts/session/directory";
import { RestoreCounts } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import { skippedFileWords } from "#renderer/components/RestorePrompt/preview.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Fork from this message, naming the actual worktree and file changes before creating it. */
export function ForkPrompt({
  sessionId,
  anchorCursor,
  name,
  onCancel,
}: SessionForkPreviewRequest & {
  readonly name?: string;
  readonly onCancel: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const locked = useConversationLock() !== undefined;
  const destinations = useSessionDestinations();
  const [preview, setPreview] = useState<SessionForkPreviewResponse>();
  const [failure, setFailure] = useState<string>();
  const [forkId, setForkId] = useState<string>();
  const [clientIdempotencyKey] = useState(() => crypto.randomUUID());
  const [busy, setBusy] = useState(false);
  const prompt = useRef<HTMLDivElement>(null);
  const opener = useRef<HTMLElement | null>(null);
  useLayoutEffect(() => {
    const active = prompt.current?.ownerDocument.activeElement;
    if (isHTMLElement(active) && !prompt.current?.contains(active)) opener.current = active;
    prompt.current?.querySelector("button")?.focus({ preventScroll: true });
  }, []);
  const cancel = (): void => {
    if (busy) return;
    if (opener.current?.isConnected) opener.current.focus({ preventScroll: true });
    onCancel();
  };
  const dismissFork = useViewDismissal("fork", () => {
    return isVisibleKeyTarget(prompt.current) ? cancel : undefined;
  });
  useEffect(() => {
    if (locked) return;
    const controller = new AbortController();
    void callDaemon(
      bridge,
      "session.fork.preview",
      { sessionId, anchorCursor },
      {
        signal: controller.signal,
      },
    ).then((reply) => {
      if (controller.signal.aborted) {
        return;
      }
      if (reply.status === "refused") {
        const { code, reason, detail } = reply.refusal;
        setFailure(`Couldn't preview fork · ${refusalCause(code, reason, detail)}`);
      } else {
        setPreview(reply.value);
      }
    });
    return () => controller.abort();
  }, [bridge, sessionId, anchorCursor, locked]);

  async function fork(): Promise<void> {
    if (busy || (locked && forkId === undefined)) {
      return;
    }
    if (forkId !== undefined) {
      destinations.openSession(forkId);
      onCancel();
      return;
    }
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "session.fork", {
      sessionId,
      anchorCursor,
      ...(name === undefined || name === "" ? {} : { name }),
      clientIdempotencyKey,
    });
    setBusy(false);
    if (reply.status === "refused") {
      const { code, reason, detail } = reply.refusal;
      setFailure(`Fork failed · ${refusalCause(code, reason, detail)}`);
      return;
    }
    const result = reply.value;
    if (result.shape === "project") {
      const skipped = result.files?.skipped.map(skippedFileWords) ?? [];
      if (result.failure !== undefined || skipped.length > 0) {
        setForkId(result.sessionId);
        setFailure(
          ["Fork created", result.failure?.reason, ...skipped].filter(Boolean).join(" · "),
        );
        return;
      }
    }
    destinations.openSession(result.sessionId);
    onCancel();
  }

  return (
    <div
      className="meridian-restore meridian-restore--message"
      ref={prompt}
      aria-busy={busy}
      onKeyDown={dismissFork}
    >
      {preview === undefined || forkId !== undefined ? null : (
        <>
          <AnnouncedLine
            element="div"
            className="meridian-restore__title"
            words={`Fork ${quantity(preview.turnCount, "turn")}?`}
            politeness="polite"
          />
          {preview.workingFolder === undefined ? null : (
            <div>
              {["New worktree", preview.worktreeName, preview.workingFolder, preview.baseCommit]
                .filter(Boolean)
                .join(" · ")}
            </div>
          )}
          <div>Level and tools carry over</div>
          {preview.files === undefined ? null : <RestoreCounts preview={preview.files} />}
        </>
      )}
      {failure === undefined ? null : (
        <AnnouncedLine
          element="div"
          className="meridian-restore__failure"
          words={failure}
          politeness="assertive"
        />
      )}
      <div className="meridian-restore__actions">
        <button
          type="button"
          disabled={busy}
          className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
          onClick={cancel}
        >
          {forkId === undefined ? "Cancel" : "Close"}
        </button>
        {preview === undefined ? null : (
          <button
            type="button"
            disabled={busy || (locked && forkId === undefined)}
            className="meridian-action-button meridian-action-button--compact meridian-accent-fill"
            onClick={() => {
              void fork();
            }}
          >
            {forkId === undefined ? "Fork" : "Open fork"}
          </button>
        )}
      </div>
    </div>
  );
}
