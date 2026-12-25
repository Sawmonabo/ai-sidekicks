import type { FilePathRef } from "#shared/preload-api.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Open only a file the service offered in the active checkout. Display names alone can be copied. */
export function FileActions({ path, fileRef, line, reload }: FileActionsProps): React.JSX.Element {
  const bridge = usePlatformBridge();
  const copy = useClipboardCopy({ text: path });
  const { value: state, publish } = useSubjectScopedState<"idle" | "busy" | Refusal>(
    bridge,
    JSON.stringify([path, fileRef, line]),
    () => "idle",
  );

  async function open(): Promise<void> {
    if (fileRef === undefined) return;
    publish("busy");
    try {
      await bridge.native.openInEditor(fileRef, line);
      publish("idle");
    } catch {
      publish(
        refuse(
          "review",
          "file-not-opened",
          reload
            ? "Couldn’t open in editor. Reload if the file changed."
            : "Couldn’t open in editor.",
        ),
      );
    }
  }

  return (
    <>
      {fileRef !== undefined && (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={state === "busy"}
          onClick={() => void open()}
        >
          Open in editor
        </button>
      )}
      {typeof state === "object" && (
        <InlineRefusal
          {...state}
          attempt={state}
          action={
            reload && (
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() => {
                  publish("idle");
                  reload();
                }}
              >
                Reload
              </button>
            )
          }
        />
      )}
      <CopyButton clipboardCopy={copy} label="Copy path" />
    </>
  );
}

interface FileActionsProps {
  readonly path: string;
  readonly fileRef?: FilePathRef | undefined;
  readonly line?: number | undefined;
  readonly reload?: (() => void) | undefined;
}
