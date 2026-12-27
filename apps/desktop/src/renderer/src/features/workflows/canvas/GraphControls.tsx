import "./GraphControls.css";

import { Panel, useReactFlow, useStore, type FitViewOptions } from "@xyflow/react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { ActionButton } from "../components/ActionButton.js";

/** The same viewport actions in an editable workflow, a version comparison and a run. */
export function GraphControls(props: {
  readonly fit: Pick<FitViewOptions, "maxZoom" | "padding">;
  readonly onMove?: () => void;
  readonly addNote?: (() => void) | undefined;
}): React.JSX.Element {
  const flow = useReactFlow();
  const atMinimum = useStore((state) => state.transform[2] <= state.minZoom);
  const atMaximum = useStore((state) => state.transform[2] >= state.maxZoom);
  const empty = useStore((state) => state.nodes.length === 0);
  return (
    <Panel
      position="bottom-left"
      className="meridian-graph-controls"
      onKeyDown={(event) => event.stopPropagation()}
    >
      <HoverLabel text="Zoom in" textRole="name" side="right">
        <ActionButton
          tone="raised"
          disabled={atMaximum}
          focusableWhenDisabled
          onClick={() => {
            props.onMove?.();
            void flow.zoomIn();
          }}
        >
          <Glyph name="plus" />
        </ActionButton>
      </HoverLabel>
      <HoverLabel text="Zoom out" textRole="name" side="right">
        <ActionButton
          tone="raised"
          disabled={atMinimum}
          focusableWhenDisabled
          onClick={() => {
            props.onMove?.();
            void flow.zoomOut();
          }}
        >
          <Glyph name="minus" />
        </ActionButton>
      </HoverLabel>
      <HoverLabel text="Fit view" textRole="name" side="right">
        <ActionButton
          tone="raised"
          disabled={empty}
          focusableWhenDisabled
          onClick={() => {
            props.onMove?.();
            void flow.fitView(props.fit);
          }}
        >
          <Glyph name="expand" />
        </ActionButton>
      </HoverLabel>
      {props.addNote !== undefined && (
        <HoverLabel text="Add a note" textRole="name" side="right">
          <ActionButton tone="raised" onClick={props.addNote}>
            <Glyph name="artifact" />
          </ActionButton>
        </HoverLabel>
      )}
    </Panel>
  );
}
