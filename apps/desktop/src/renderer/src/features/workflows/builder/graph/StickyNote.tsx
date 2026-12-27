import { NodeResizer, type Node, type NodeProps } from "@xyflow/react";
import type { WorkflowStickyNote } from "@ai-sidekicks/contracts/workflow/definition/document";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { GRID } from "./selection.js";

/** Canvas notes are layout only and cannot connect to a step. */
export type CanvasNote = Node<
  { readonly note: WorkflowStickyNote; readonly update: (note: WorkflowStickyNote) => void },
  "note"
>;

const MIN_WIDTH = GRID * 6;
const MIN_HEIGHT = GRID * 4;

/** Each press grows or shrinks the selected note by one canvas grid interval. */
export function ResizeNote({ note, update }: CanvasNote["data"]): React.JSX.Element {
  return (
    <WorkflowPopover label="Resize" title="Resize note">
      <ActionButton onClick={() => update({ ...note, width: note.width + GRID })}>
        Wider
      </ActionButton>
      <ActionButton
        disabled={note.width <= MIN_WIDTH}
        onClick={() => update({ ...note, width: Math.max(MIN_WIDTH, note.width - GRID) })}
      >
        Narrower
      </ActionButton>
      <ActionButton onClick={() => update({ ...note, height: note.height + GRID })}>
        Taller
      </ActionButton>
      <ActionButton
        disabled={note.height <= MIN_HEIGHT}
        onClick={() => update({ ...note, height: Math.max(MIN_HEIGHT, note.height - GRID) })}
      >
        Shorter
      </ActionButton>
    </WorkflowPopover>
  );
}

/** A note's resize is one history entry no matter how many pointer moves it took. */
export function StickyNote({ data, selected }: NodeProps<CanvasNote>): React.JSX.Element {
  return (
    <>
      <NodeResizer
        isVisible={selected}
        minWidth={MIN_WIDTH}
        minHeight={MIN_HEIGHT}
        onResizeEnd={(_event, box) => {
          data.update({ ...data.note, ...box });
        }}
      />
      <div className="meridian-workflow-note-grip" />
      <textarea
        className="meridian-workflow-note nodrag nowheel"
        aria-label="Note"
        value={data.note.text}
        onChange={(event) => {
          data.update({ ...data.note, text: event.target.value });
        }}
      />
    </>
  );
}
