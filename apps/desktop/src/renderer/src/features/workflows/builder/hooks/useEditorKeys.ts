import { useContext, useLayoutEffect } from "react";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import {
  WorkflowCommandTargetsContext,
  WorkflowCommandsVisibleContext,
} from "../../command-target.js";
import { EDITOR_ACTS, type EditorAct } from "../../contributions/editor.js";

/** Offer the mounted editor's actions through the window's command and keybinding services. */
export function useEditorKeys(resolve: (act: EditorAct) => (() => void) | undefined): void {
  const bindings = useContext(WorkflowCommandTargetsContext);
  const visible = useContext(WorkflowCommandsVisibleContext);
  const owner = useOwnerWindow().document;
  const latest = useLatestRef(resolve);
  useLayoutEffect(() => {
    if (!visible || bindings === undefined) return;
    const releases = EDITOR_ACTS.map((act) =>
      bindings.editor[act.id].adopt(
        {
          unavailable: () =>
            latest.current(act) === undefined ? "Select an editable workflow node." : undefined,
          take: () => {
            latest.current(act)?.();
          },
        },
        owner,
      ),
    );
    return () => {
      for (const release of releases) release();
    };
  }, [bindings, latest, owner, visible]);
}
