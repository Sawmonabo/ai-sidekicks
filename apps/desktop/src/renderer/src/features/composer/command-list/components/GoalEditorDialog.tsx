import { Dialog } from "@base-ui/react/dialog";
import { useRef, useSyncExternalStore } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { goalEditorFor } from "../goal.js";
import "./GoalEditorDialog.css";

/** Only an explicit native edit opens a text box. Its contents are never sent as a message. */
export function GoalEditorDialog(props: {
  readonly bridge: PlatformBridge;
  readonly session: SessionStore;
}): React.JSX.Element | null {
  const editor = goalEditorFor(props.session);
  const edit = useSyncExternalStore(editor.subscribe, editor.snapshot);
  const matchesSubmit = useLocalKeybinding("composer.send");
  const field = useRef<HTMLTextAreaElement>(null);
  const view = useSessionViews();
  if (edit === undefined || !view.isFocused || view.isFrameFolded) return null;
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) editor.close();
      }}
    >
      <OverlayDialogPopup
        backdropClassName="meridian-palette__backdrop"
        className="meridian-palette__popup"
        label="Edit goal"
        initialFocus={edit.kind === "draft" ? field : undefined}
      >
        <div className="meridian-goal-edit">
          {edit.kind === "draft" ? (
            <>
              {edit.summary === undefined ? null : (
                <AnnouncedLine element="div" words={edit.summary} politeness="assertive" />
              )}
              <label className="meridian-form__field">
                Edit goal
                <TextBox
                  fieldRef={field}
                  className="meridian-form__input"
                  rows={5}
                  maxRows={10}
                  value={edit.text}
                  readOnly={edit.busy}
                  onKeyDown={(event) => {
                    if (!matchesSubmit(event.nativeEvent)) return;
                    event.preventDefault();
                    event.stopPropagation();
                    if (!event.repeat) void editor.save(props.bridge);
                  }}
                  onChange={(event) => editor.change(event.currentTarget.value)}
                />
              </label>
              {edit.failure === undefined ? null : (
                <InlineRefusal {...edit.failure} attempt={edit.failure} />
              )}
            </>
          ) : (
            <AnnouncedLine element="div" words={edit.summary} politeness="polite" />
          )}
        </div>
        <div className="meridian-palette__footer">
          {edit.kind === "draft" ? (
            <Dialog.Close disabled={edit.busy} className="meridian-disclosure-trigger">
              Cancel
            </Dialog.Close>
          ) : null}
          <button
            type="button"
            className="meridian-action-button meridian-action-button--raised"
            disabled={edit.kind === "draft" && (edit.busy || !edit.text.trim())}
            onClick={() => {
              if (edit.kind === "saved") editor.close();
              else void editor.save(props.bridge);
            }}
          >
            {edit.kind === "saved" ? "Done" : edit.busy ? "Saving…" : "Save"}
          </button>
        </div>
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}
