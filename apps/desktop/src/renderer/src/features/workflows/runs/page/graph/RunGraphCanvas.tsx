// The canvas, and the whole of what the graph library is allowed to do here. It is the lazy chunk's
// entry (`loader.ts` imports it). The two sheets load in this order: `RunGraphCanvas.css` redefines
// the library's fallback palette at equal specificity, so it is second.

import "@xyflow/react/dist/base.css";
import "./RunGraphCanvas.css";

import { useCallback, useRef } from "react";
import {
  Panel,
  ReactFlow,
  ReactFlowProvider,
  type NodeMouseHandler,
  type NodeTypes,
} from "@xyflow/react";

import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { tokenReference } from "#renderer/styles/tokens.js";
import { WORKFLOW_CANVAS_MEASURES } from "#renderer/features/workflows/canvas/measures.js";
import { RUN_GRAPH_NODE_TYPE } from "./elements.js";
import { RunGraphNode } from "./RunGraphNode.js";
import { GraphControls } from "#renderer/features/workflows/canvas/GraphControls.js";
import { RUN_GRAPH_FIT_PADDING, useLiveStepFollow } from "./hooks/useLiveStepFollow.js";
import { useRunGraphKeyboard } from "./hooks/useRunGraphKeyboard.js";
import { useRunGraphElements } from "./hooks/useRunGraphElements.js";
import { ActionButton } from "#renderer/features/workflows/components/ActionButton.js";
import { useInViewMarks } from "../../hooks/useInViewMarks.js";

/** What the canvas draws: the workflow's document, the run's steps and counts, the selection. */
export interface RunGraphCanvasProps {
  readonly document: WorkflowDocument;
  readonly kinds: readonly WorkflowNodeKindSpec[];
  readonly run: WorkflowRunReadResponse;
  readonly selectedNodeId: string | undefined;
  /** The instant a resume time's day is counted from; it moves at midnight, not every second. */
  readonly nowMs: number;
  /** Called with a node's id when a person clicks it or presses Enter or Space on it. */
  readonly onSelectNode: (nodeId: string) => void;
}

/**
 * The node kinds this canvas renders. A module constant because the library re-registers its
 * renderers, and warns, whenever this object's identity moves.
 */
const RUN_GRAPH_NODE_TYPES: NodeTypes = { [RUN_GRAPH_NODE_TYPE]: RunGraphNode };

/**
 * How far out a long run may be zoomed. Below 0.35 (about three times the columns of 1x) the
 * names stop being readable.
 */
const RUN_GRAPH_MIN_ZOOM = 0.35;

/** How far in: a reading zoom for a long name; the graph has nothing to inspect at pixel scale. */
const RUN_GRAPH_MAX_ZOOM = 1.5;

/**
 * The arrowhead's color. The library writes it into an inline `style`, which resolves `var()`,
 * so this is the one token that reaches the library through script.
 */
const EDGE_MARKER_COLOR: string = tokenReference("edge-strong");

/** One run on its workflow's canvas, read-only, following the live step. */
export function RunGraphCanvas(props: RunGraphCanvasProps): React.JSX.Element {
  return (
    <ReactFlowProvider>
      <RunGraphFlow {...props} />
    </ReactFlowProvider>
  );
}

/** The canvas inside the library's provider, where the view can be read and moved. */
function RunGraphFlow(props: RunGraphCanvasProps): React.JSX.Element {
  const { document, run, selectedNodeId, nowMs, onSelectNode } = props;
  const canvasRef = useRef<HTMLDivElement>(null);
  const { nodes, edges, liveCenter } = useRunGraphElements(
    document,
    run,
    selectedNodeId,
    nowMs,
    props.kinds,
  );
  const follow = useLiveStepFollow(liveCenter, canvasRef);
  const markInView = useInViewMarks();
  // The canvas is held for the follow and marked in view or out of it, so the sheet holds its
  // flowing edges still while it is scrolled away.
  const attachCanvas = useCallback(
    (element: HTMLDivElement | null) => {
      canvasRef.current = element;
      const unmark = markInView(element);
      return () => {
        canvasRef.current = null;
        unmark?.();
      };
    },
    [markInView],
  );

  const selectClickedNode = useCallback<NodeMouseHandler>(
    (_event, node) => onSelectNode(node.id),
    [onSelectNode],
  );

  const { onKeyDown, onFocus } = useRunGraphKeyboard(nodes, follow, onSelectNode);

  return (
    <div
      ref={attachCanvas}
      className="meridian-run-graph__canvas"
      style={WORKFLOW_CANVAS_MEASURES}
      onKeyDown={onKeyDown}
      onFocus={onFocus}
    >
      <ReactFlow
        aria-label="Run graph"
        nodes={nodes}
        edges={edges}
        nodeTypes={RUN_GRAPH_NODE_TYPES}
        onNodeClick={selectClickedNode}
        onMoveStart={follow.stopOnPersonMove}
        // Read-only, one prop per gesture: nothing on this canvas can change a run. Selection is
        // the page's, so the library selects nothing of its own.
        nodesDraggable={false}
        nodesConnectable={false}
        elementsSelectable={false}
        edgesReconnectable={false}
        disableKeyboardA11y
        deleteKeyCode={null}
        selectionKeyCode={null}
        multiSelectionKeyCode={null}
        zoomActivationKeyCode={HOST_KEYBOARD_CONVENTION.applicationModifier}
        nodesFocusable
        edgesFocusable={false}
        minZoom={RUN_GRAPH_MIN_ZOOM}
        maxZoom={RUN_GRAPH_MAX_ZOOM}
        defaultMarkerColor={EDGE_MARKER_COLOR}
        // The console's scheme is carried by the tokens the sheet sets, so the library's dark
        // rules must never match; `light` keeps that true if the library's default changes.
        colorMode="light"
      >
        <GraphControls fit={{ padding: RUN_GRAPH_FIT_PADDING }} onMove={follow.stopFollowing} />
        {follow.canReturnToLiveStep ? (
          <Panel position="top-right">
            <ActionButton
              tone="raised"
              aria-label="Follow the live step now"
              // The chip's own keys are a press, not a key on the canvas.
              onKeyDown={(event) => event.stopPropagation()}
              onClick={follow.resumeFollowing}
            >
              now
            </ActionButton>
          </Panel>
        ) : null}
      </ReactFlow>
    </div>
  );
}
