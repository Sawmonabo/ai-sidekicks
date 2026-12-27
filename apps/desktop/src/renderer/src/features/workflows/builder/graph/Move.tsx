import { useState } from "react";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type {
  WorkflowStickyNote,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { EDITOR_ACTS } from "../../contributions/editor.js";

/** Each press uses the same grid distance as the corresponding arrow key. */
export function Move(props: {
  readonly nodes: readonly WorkflowTriggerNode[];
  readonly notes: readonly WorkflowStickyNote[];
  readonly selected: ReadonlySet<string>;
  readonly add: (id: string) => void;
  readonly nudge: (x: number, y: number) => void;
}): React.JSX.Element {
  const [open, setOpen] = useState(false);
  const total = props.nodes.length + props.notes.length;
  return (
    <WorkflowPopover label="Move" open={open} onOpenChange={setOpen}>
      {open && total > 1 && (
        <label>
          Add to selection
          <select
            value=""
            disabled={props.selected.size === total}
            onChange={(event) => props.add(event.target.value)}
          >
            <option value="" disabled>
              {formatCount(props.selected.size)} selected
            </option>
            {props.nodes.map((node) =>
              props.selected.has(node.id) ? null : (
                <option key={node.id} value={node.id}>
                  {node.name}
                </option>
              ),
            )}
            {props.notes.map((note, index) =>
              props.selected.has(note.id) ? null : (
                <option key={note.id} value={note.id}>
                  Note {formatCount(index + 1)}
                  {note.text && ` · ${note.text}`}
                </option>
              ),
            )}
          </select>
        </label>
      )}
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
