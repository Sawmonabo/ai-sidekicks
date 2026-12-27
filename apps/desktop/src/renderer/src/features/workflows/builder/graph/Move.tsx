import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { EDITOR_ACTS } from "../../contributions/editor.js";

/** Each press uses the same grid distance as the corresponding arrow key. */
export function Move(props: { readonly nudge: (x: number, y: number) => void }): React.JSX.Element {
  return (
    <WorkflowPopover label="Move">
      {EDITOR_ACTS.map(
        (act) =>
          "x" in act && (
            <ActionButton key={act.id} onClick={() => props.nudge(act.x, act.y)}>
              {act.title}
            </ActionButton>
          ),
      )}
    </WorkflowPopover>
  );
}
