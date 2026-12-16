import { NodeResizer, type Node, type NodeProps } from "@xyflow/react";
import type { WorkflowStickyNote } from "@ai-sidekicks/contracts/workflow/definition/document";
import { GRID } from "./selection.js";

/** Canvas notes are layout only and cannot connect to a step. */
export type CanvasNote = Node<
  { readonly note: WorkflowStickyNote; readonly update: (note: WorkflowStickyNote) => void },
  "note"
>;

/** A note's resize is one history entry no matter how many pointer moves it took. */
export function StickyNote({ data, selected }: NodeProps<CanvasNote>): React.JSX.Element {
  return (
    <>
      <NodeResizer
        isVisible={selected}
        minWidth={GRID * 6}
        minHeight={GRID * 4}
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
