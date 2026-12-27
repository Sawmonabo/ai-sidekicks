import { Menu } from "@base-ui/react/menu";
import {
  contextMenuAnchor,
  opensContextMenu,
  type ContextMenuAnchor,
} from "#renderer/components/OverlayPopups/context-menu.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import type { DiffFile } from "../model.js";
import type { FilePathRef } from "#shared/preload-api.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Open only a file the service offered in the active checkout. Display names alone can be copied. */
export function FileActions({
  path,
  fileRef,
  editor,
  line,
  reload,
}: FileActionsProps): React.JSX.Element {
  const bridge = usePlatformBridge();
  const copy = useClipboardCopy({ text: path });
  const key = JSON.stringify([path, fileRef, line]);
  const scope = useReadScope(editor ?? bridge, key);
  const { value: state, publish } = useSubjectScopedState<"idle" | "busy" | Refusal>(
    scope,
    undefined,
    () => "idle",
  );

  const { value: anchor, publish: setAnchor } = useSubjectScopedState<
    ContextMenuAnchor | undefined
  >(scope, undefined, () => undefined);

  async function open(action: "editor" | "reveal"): Promise<void> {
    if (state === "busy" || !bridge.native.openInEditor || !bridge.native.revealInFileExplorer)
      return;
    const press = scope.openRound();
    if (!press.isCurrent) return;
    publish("busy");
    try {
      const ref = editor ? await editor.read(press.signal) : fileRef;
      if (!press.isCurrent) return;
      if (!ref) throw new Error("The file is unavailable.");
      if (action === "reveal") await bridge.native.revealInFileExplorer(ref);
      else await bridge.native.openInEditor(ref, line);
      press.settle(() => publish("idle"));
    } catch {
      if (!press.isCurrent) return;
      const detail =
        action === "editor" ? "Couldn’t open in editor." : "Couldn’t show the file in its folder.";
      publish(
        refuse(
          "review",
          "file-not-opened",
          reload ? detail + " Reload if the file changed." : detail,
        ),
      );
    }
  }

  return (
    <>
      {bridge.native.openInEditor &&
        bridge.native.revealInFileExplorer &&
        (fileRef !== undefined || editor !== undefined) && (
          <button
            type="button"
            className="meridian-clickable-word"
            data-hold-menu=""
            aria-disabled={state === "busy"}
            aria-description={`Context menu · ${bridge.app.hostWords.reveal}`}
            aria-keyshortcuts="Shift+F10"
            onClick={() => void open("editor")}
            onContextMenu={(event) => {
              event.preventDefault();
              if (state === "busy") return;
              event.currentTarget.focus({ preventScroll: true });
              setAnchor(contextMenuAnchor(event));
            }}
            onKeyDown={(event) => {
              if (state === "busy" || !opensContextMenu(event)) return;
              event.preventDefault();
              setAnchor(event.currentTarget);
            }}
          >
            Open in editor
          </button>
        )}
      {anchor && (
        <Menu.Root
          open
          onOpenChange={(isOpen) => {
            if (!isOpen) setAnchor(undefined);
          }}
        >
          <OverlayMenuPopup anchor={anchor} className="meridian-move-menu">
            <Menu.Item className="meridian-move-menu__row" onClick={() => void open("editor")}>
              Open in editor
            </Menu.Item>
            <Menu.Item className="meridian-move-menu__row" onClick={() => void open("reveal")}>
              {bridge.app.hostWords.reveal}
            </Menu.Item>
          </OverlayMenuPopup>
        </Menu.Root>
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
  readonly editor?: DiffFile["editor"];
  readonly line?: number | undefined;
  readonly reload?: (() => void) | undefined;
}
