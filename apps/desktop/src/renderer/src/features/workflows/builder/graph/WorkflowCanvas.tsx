import { useEditorKeys } from "../hooks/useEditorKeys.js";
import { useMemo, useRef, useState } from "react";
import {
  Background,
  Controls,
  MarkerType,
  MiniMap,
  Panel,
  ReactFlow,
  ReactFlowProvider,
  SelectionMode,
  useReactFlow,
  useViewport,
  type Connection,
  type EdgeTypes,
  type NodeTypes,
  type NodeChange,
} from "@xyflow/react";
import type {
  WorkflowCanvasPoint,
  WorkflowDocument,
  WorkflowDraftDocument,
  WorkflowNodeId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { formatPercent, widestCompactCount } from "#renderer/lib/wire/figures.js";
import { readWorkflowSelection } from "#renderer/services/workflow-input.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { tokenReference } from "#renderer/styles/tokens.js";
import { kindOf, workflowKindGlyph } from "../../canvas/kinds.js";
import { WORKFLOW_CANVAS_MEASURES } from "../../canvas/measures.js";
import { deriveNodeBoxSize } from "../../canvas/node-box.js";
import { ActionButton } from "../../components/ActionButton.js";
import type { WorkflowReadSources } from "../../reading.js";
import { useInViewMarks } from "../../runs/hooks/useInViewMarks.js";
import { flowingEdgeIds, runGraphNodeViews } from "../../runs/page/graph/node-views.js";
import type { PartialExecution } from "../../hooks/useWorkflowStart.js";
import { nodeKindWords } from "../../words.js";
import { removeSelection, replaceNode, sameConnection, workflowNodes } from "../document.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";
import { connectionIssue, insertKind, wireEdge, type Placement } from "./connection.js";
import { LinkEdge, type CanvasLink } from "./LinkEdge.js";
import { Palette, KIND_DRAG_TYPE } from "./Palette.js";
import { GRID, pasteSelection, selectionOf } from "./selection.js";
import { StepNode, type StepBox } from "./StepNode.js";
import { StickyNote, type CanvasNote } from "./StickyNote.js";

interface CanvasProps {
  readonly askSave: (() => void) | undefined;
  readonly kinds: WorkflowNodeKindSpec[];
  readonly editing: WorkflowEditing;
  readonly run: WorkflowRunReadResponse | undefined;
  readonly runDocument: WorkflowDocument | undefined;
  readonly dirty: ReadonlySet<WorkflowNodeId> | undefined;
  readonly sources: WorkflowReadSources;
  readonly startRun: ((execution: PartialExecution) => void) | undefined;
}
type Box = StepBox | CanvasNote;
const NODE_TYPES: NodeTypes = { step: StepNode, note: StickyNote };
const EDGE_TYPES: EdgeTypes = { link: LinkEdge };
const GRID_SIZE: [number, number] = [GRID, GRID];

/** Isolate the editable viewport from any run graph in this window. */
export function WorkflowCanvas(props: CanvasProps): React.JSX.Element {
  return (
    <ReactFlowProvider>
      <Canvas {...props} />
    </ReactFlowProvider>
  );
}

function Canvas({
  editing,
  kinds,
  run,
  runDocument,
  dirty,
  sources,
  startRun,
  askSave,
}: CanvasProps): React.JSX.Element {
  const { document, graph, change, selected, select, report } = editing;
  const { layout, trigger } = document;
  const [placement, setPlacement] = useState<Placement>();
  const { nodes: selection, edges: links } = editing.selection;
  const [moving, setMoving] = useState(new Map<string, WorkflowCanvasPoint>());
  const [reason, setReason] = useState<string>();
  const reconnect = useRef<string | undefined>(undefined);
  const didReconnect = useRef(false);
  const root = useRef<HTMLDivElement>(null);
  const mark = useInViewMarks();
  const cards = useDrawOverlayScrollbar<HTMLDivElement>();
  const flow = useReactFlow<Box, CanvasLink>();
  const viewport = useViewport();
  const locale = useClockLocale();
  const countFigure = useMemo(() => widestCompactCount(), []);
  const nodes = workflowNodes(document);
  const status =
    runDocument === undefined || run === undefined
      ? []
      : runGraphNodeViews(
          runDocument,
          run.steps,
          run.edgeItemCounts,
          sources.clock.now(),
          locale,
          nodes,
        );
  const views = new Map(status.map((view) => [view.node.id, view]));
  const flowing =
    runDocument === undefined || run === undefined
      ? new Set<string>()
      : flowingEdgeIds(runDocument, run.steps);
  const previousEdges = new Map(runDocument?.edges.map((edge) => [edge.id, edge]));
  const counts = new Map(run?.edgeItemCounts.map((row) => [row.edgeId, row.itemCount]));
  const catalog = editing.callbackTools.state;
  const disabled = new Set(nodes.filter((node) => node.disabled).map((node) => node.id));
  const unresolvedPackages = useMemo(
    () => new Set(editing.saved?.packageWarnings.map((warning) => warning.nodeId)),
    [editing.saved],
  );
  const boxes: Box[] = nodes.map((node) => {
    const kind = kindOf(kinds, node);
    const handles = graph.nodeHandles[node.id];
    const view = views.get(node.id);
    const stale = dirty?.has(node.id) === true && view !== undefined && view.status !== "pending";
    const size = deriveNodeBoxSize({
      kindWords: kind?.displayName ?? nodeKindWords(node.kind),
      countFigure,
      handles,
      hasExtraLine: view?.errorLine !== undefined,
    });
    return {
      id: node.id,
      type: "step",
      ...size,
      position: moving.get(node.id) ?? layout?.nodes[node.id] ?? { x: 0, y: 0 },
      selected: selection.has(node.id),
      ariaLabel: `${view?.accessibleName ?? node.name}${stale ? " · Stale" : ""}`,
      data: {
        node,
        kind,
        handles,
        packagesNotLocked: unresolvedPackages.has(node.id),
        agents: editing.agents,
        callbackTools: catalog.kind === "loaded" ? catalog.value : undefined,
        view,
        stale,
        pinned: document.pinData?.[node.id] !== undefined,
        rename: (name) => {
          change(replaceNode(document, { ...node, name }), `Renamed ${node.name} to ${name}`);
        },
      },
    };
  });
  for (const note of layout?.notes ?? [])
    boxes.push({
      id: note.id,
      type: "note",
      position: moving.get(note.id) ?? { x: note.x, y: note.y },
      width: note.width,
      height: note.height,
      selected: selection.has(note.id),
      data: {
        note,
        update: (next) => {
          change(
            {
              ...document,
              layout: {
                ...layout,
                nodes: layout?.nodes ?? {},
                notes: layout?.notes?.map((value) => (value.id === note.id ? next : value)) ?? [],
              },
            },
            undefined,
            next.text === note.text ? undefined : `note-${note.id}`,
          );
        },
      },
    });
  const edges: CanvasLink[] = document.edges.map((edge) => ({
    ...edge,
    type: "link",
    animated: flowing.has(edge.id) && sameConnection(previousEdges.get(edge.id), edge),
    selected: links.has(edge.id),
    className:
      disabled.has(edge.source) || disabled.has(edge.target)
        ? "meridian-workflow-edge--disabled"
        : "",
    markerEnd: { type: MarkerType.ArrowClosed, color: tokenReference("edge-strong") },
    data: {
      count: sameConnection(previousEdges.get(edge.id), edge) ? counts.get(edge.id) : undefined,
      split: (point) => {
        setPlacement({ point, source: edge.source, sourceHandle: edge.sourceHandle, split: edge });
      },
      remove: () => {
        change(removeSelection(document, new Set(), new Set([edge.id])), "Removed connection");
      },
    },
  }));
  const matching =
    placement?.source === undefined
      ? undefined
      : graph.nodeHandles[placement.source]?.outputs.find(
          (handle) => handle.id === placement.sourceHandle,
        );
  const palette = kinds.filter(
    (kind) =>
      (trigger === undefined || kind.category !== "trigger") &&
      (matching === undefined || kind.inputs.some((input) => input.type === matching.type)),
  );
  function center(): WorkflowCanvasPoint {
    const bounds = root.current?.getBoundingClientRect();
    if (bounds === undefined) return { x: 0, y: 0 };
    const point = flow.screenToFlowPosition(
      { x: bounds.left + bounds.width / 2, y: bounds.top + bounds.height / 2 },
      { snapToGrid: true },
    );
    const column = boxes
      .filter((box) => Math.abs(box.position.x - point.x) < (box.width ?? GRID))
      .sort((left, right) => left.position.y - right.position.y);
    for (const box of column) {
      const height = box.height ?? GRID;
      if (point.y + height > box.position.y && point.y < box.position.y + height)
        point.y = Math.ceil((box.position.y + height) / GRID) * GRID + GRID;
    }
    return point;
  }
  function pick(spec: WorkflowNodeKindSpec, point?: WorkflowCanvasPoint): void {
    try {
      const result = insertKind(document, kinds, spec, placement ?? { point: point ?? center() });
      change(result.document, `Added ${spec.displayName}`, `${result.nodeId}/placement`);
      select([result.nodeId]);
      setPlacement(undefined);
      setReason(undefined);
    } catch (error: unknown) {
      report(error instanceof Error ? error.message : "Couldn’t add this node.");
    }
  }
  function connect(link: Connection, replace?: string): void {
    const edge = wireEdge(link, replace ?? crypto.randomUUID());
    const issue = connectionIssue(graph, edge, document);
    setReason(issue);
    if (issue !== undefined) return;
    change(
      { ...document, edges: [...document.edges.filter((row) => row.id !== replace), edge] },
      "Connected nodes",
    );
  }
  function paste(source: string | WorkflowDraftDocument): void {
    try {
      const fragment = typeof source === "string" ? readWorkflowSelection(source) : source;
      const result = pasteSelection(document, fragment, kinds);
      change(result.document, "Pasted selection");
      select(result.ids);
      setPlacement(undefined);
      setReason(undefined);
      report(undefined);
    } catch (error: unknown) {
      report(error instanceof Error ? error.message : "Couldn’t paste this selection.");
    }
  }
  function move(positions: Map<string, WorkflowCanvasPoint>): void {
    const points = { ...layout?.nodes };
    for (const node of nodes) {
      const position = positions.get(node.id);
      if (position !== undefined) points[node.id] = position;
    }
    const notes = layout?.notes?.map((note) => ({ ...note, ...positions.get(note.id) })) ?? [];
    change({ ...document, layout: { ...layout, nodes: points, notes } });
  }
  function onNodesChange(changes: NodeChange<Box>[]): void {
    const moved = new Map(moving);
    let commit = false;
    for (const item of changes) {
      if (item.type === "position" && item.position !== undefined) {
        moved.set(item.id, item.position);
        if (item.dragging === false) commit = true;
      }
    }
    editing.updateSelection(
      "nodes",
      changes.filter((item) => item.type === "select"),
    );
    if (commit) {
      move(moved);
      setMoving(new Map());
    } else if (changes.some((item) => item.type === "position")) setMoving(moved);
  }
  function textTarget(target: EventTarget): boolean {
    return (target as Element).closest("input,textarea,select,[contenteditable]") !== null;
  }
  function keys(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (textTarget(event.target)) return;
    const id = (event.target as HTMLElement).closest<HTMLElement>(".react-flow__node")?.dataset[
      "id"
    ];
    if (event.key === "Escape" && (placement !== undefined || reason !== undefined)) {
      event.preventDefault();
      setPlacement(undefined);
      setReason(undefined);
      return;
    }
    if (event.key === "Enter" && id !== undefined) {
      select([id]);
      return;
    }
    if (
      event.getModifierState(HOST_KEYBOARD_CONVENTION.applicationModifier) &&
      event.code === "KeyA"
    ) {
      event.preventDefault();
      select(boxes.map((box) => box.id));
      return;
    }
  }
  useEditorKeys((act) => {
    if (act.id === "save") return askSave;
    if (act.id === "undo") return editing.undo;
    if (act.id === "redo") return editing.redo;
    const canvas = root.current;
    const focused = canvas?.ownerDocument.activeElement;
    if (
      canvas === null ||
      focused == null ||
      !canvas.contains(focused) ||
      !focused.matches(".react-flow__node")
    )
      return undefined;
    const id = focused.getAttribute("data-id");
    const box = boxes.find((box) => box.id === id);
    if (box === undefined) return undefined;
    return () => {
      move(
        new Map([[box.id, { x: box.position.x + GRID * act.x, y: box.position.y + GRID * act.y }]]),
      );
    };
  });
  return (
    <>
      <Palette
        kinds={palette}
        choose={pick}
        cancel={
          placement === undefined
            ? undefined
            : () => {
                setPlacement(undefined);
              }
        }
      />
      <div
        className="meridian-workflow-canvas"
        style={WORKFLOW_CANVAS_MEASURES}
        ref={root}
        onKeyDown={keys}
        onCopy={(event) => {
          if (!textTarget(event.target) && selection.size > 0) {
            event.preventDefault();
            event.clipboardData.setData(
              "text/plain",
              JSON.stringify(selectionOf(document, selection)),
            );
          }
        }}
        onPaste={(event) => {
          if (textTarget(event.target)) return;
          event.preventDefault();
          paste(event.clipboardData.getData("text/plain"));
        }}
        onDragOver={(event) => {
          if (event.dataTransfer.types.includes(KIND_DRAG_TYPE)) {
            event.preventDefault();
            event.dataTransfer.dropEffect = "copy";
          }
        }}
        onDrop={(event) => {
          const spec = palette.find(
            (kind) => kind.kind === event.dataTransfer.getData(KIND_DRAG_TYPE),
          );
          if (spec === undefined) return;
          event.preventDefault();
          pick(
            spec,
            flow.screenToFlowPosition({ x: event.clientX, y: event.clientY }, { snapToGrid: true }),
          );
        }}
      >
        <div ref={mark} className="meridian-workflow-drawing">
          <ReactFlow<Box, CanvasLink>
            aria-label="Workflow graph"
            nodes={boxes}
            edges={edges}
            nodeTypes={NODE_TYPES}
            edgeTypes={EDGE_TYPES}
            {...(layout?.viewport === undefined ? {} : { defaultViewport: layout.viewport })}
            fitView={layout?.viewport === undefined && boxes.length > 0}
            onNodesChange={onNodesChange}
            onEdgesChange={(changes) => {
              editing.updateSelection(
                "edges",
                changes.filter((item) => item.type === "select"),
              );
            }}
            onMoveEnd={(_event, next) => {
              if (_event !== null)
                change(
                  {
                    ...document,
                    layout: { ...layout, nodes: layout?.nodes ?? {}, viewport: next },
                  },
                  undefined,
                  "viewport",
                );
            }}
            onNodeClick={(_event, node) => {
              if (node.type === "step") editing.setInspectorOpen(true);
            }}
            onPaneClick={() => {
              select([]);
              setPlacement(undefined);
              setReason(undefined);
            }}
            onConnect={(connection) => {
              connect(connection);
            }}
            onConnectEnd={(event, state) => {
              if (
                reconnect.current !== undefined ||
                state.fromHandle?.type !== "source" ||
                state.toHandle !== null ||
                state.fromHandle.id == null
              )
                return;
              const point = "changedTouches" in event ? event.changedTouches[0] : event;
              if (point !== undefined)
                setPlacement({
                  point: flow.screenToFlowPosition(
                    { x: point.clientX, y: point.clientY },
                    { snapToGrid: true },
                  ),
                  source: state.fromHandle.nodeId as WorkflowNodeId,
                  sourceHandle: state.fromHandle.id,
                });
            }}
            onReconnectStart={(_event, edge) => {
              reconnect.current = edge.id;
              didReconnect.current = false;
            }}
            onReconnect={(edge, connection) => {
              didReconnect.current = true;
              connect(connection, edge.id);
            }}
            onReconnectEnd={(_event, edge, _handle, state) => {
              if (!didReconnect.current && state.toHandle === null) edge.data?.remove();
              reconnect.current = undefined;
            }}
            isValidConnection={(connection) => {
              const issue = connectionIssue(
                graph,
                wireEdge(connection, reconnect.current ?? "connection"),
                document,
              );
              setReason(issue);
              return issue === undefined;
            }}
            connectionLineStyle={reason === undefined ? {} : { stroke: tokenReference("red-mark") }}
            nodesFocusable
            disableKeyboardA11y
            deleteKeyCode={null}
            multiSelectionKeyCode="Shift"
            selectionKeyCode={null}
            selectionMode={SelectionMode.Partial}
            selectionOnDrag
            panOnScroll
            zoomOnScroll={false}
            panOnDrag={[1]}
            panActivationKeyCode="Space"
            snapToGrid
            snapGrid={GRID_SIZE}
            onlyRenderVisibleElements={boxes.length > 150}
            colorMode="light"
          >
            <Background gap={GRID} />
            <Controls showInteractive={false} />
            <MiniMap pannable zoomable />
            <Panel position="bottom-center">
              <div className="meridian-workflow-line">
                <ActionButton
                  tone="raised"
                  onClick={() => {
                    const id = crypto.randomUUID();
                    const note = { id, text: "", ...center(), width: GRID * 13, height: GRID * 8 };
                    change(
                      {
                        ...document,
                        layout: {
                          ...layout,
                          nodes: layout?.nodes ?? {},
                          notes: [...(layout?.notes ?? []), note],
                        },
                      },
                      "Added a note",
                    );
                    select([id]);
                  }}
                >
                  Add a note
                </ActionButton>
                <span>{formatPercent(viewport.zoom)}</span>
              </div>
            </Panel>
            {selected !== undefined && (
              <Panel position="top-center">
                <div className="meridian-workflow-line">
                  {!editing.isSelectionToolOnly && (
                    <>
                      <ActionButton
                        tone="raised"
                        disabled={startRun === undefined}
                        onClick={() => {
                          startRun?.({
                            scope: "node",
                            nodeId: selected.id,
                            ...(dirty === undefined ? {} : { dirtyNodeIds: [...dirty] }),
                          });
                        }}
                      >
                        Run this node
                      </ActionButton>
                      <ActionButton
                        tone="raised"
                        disabled={startRun === undefined}
                        onClick={() => {
                          startRun?.({
                            scope: "fromHere",
                            nodeId: selected.id,
                            ...(dirty === undefined ? {} : { dirtyNodeIds: [...dirty] }),
                          });
                        }}
                      >
                        Run from here
                      </ActionButton>
                    </>
                  )}
                  <ActionButton
                    tone="raised"
                    onClick={() => {
                      change(replaceNode(document, { ...selected, disabled: !selected.disabled }));
                    }}
                  >
                    {selected.disabled ? "Enable" : "Disable"}
                  </ActionButton>
                  {trigger?.id !== selected.id && (
                    <ActionButton
                      tone="raised"
                      onClick={() => {
                        paste(selectionOf(document, new Set([selected.id])));
                      }}
                    >
                      Duplicate
                    </ActionButton>
                  )}
                  {!editing.inspectorOpen && (
                    <ActionButton
                      tone="raised"
                      onClick={() => {
                        editing.setInspectorOpen(true);
                      }}
                    >
                      Open inspector
                    </ActionButton>
                  )}
                  <ActionButton tone="raised" onClick={editing.deleteSelection}>
                    Delete
                  </ActionButton>
                </div>
              </Panel>
            )}
          </ReactFlow>
        </div>
        {nodes.length === 0 && placement === undefined && (
          <section className="meridian-workflow-triggers" ref={cards}>
            <h2>Pick a trigger</h2>
            <p>
              Every workflow has exactly one. Place anything else from the palette to start there.
            </p>
            <div>
              {kinds
                .filter((kind) => kind.category === "trigger")
                .map((kind) => (
                  <button
                    type="button"
                    className="meridian-workflow-kind"
                    key={kind.kind}
                    onClick={() => {
                      pick(kind);
                    }}
                  >
                    <Glyph name={workflowKindGlyph(kind)} />
                    <strong>{kind.displayName}</strong>
                    <small>{kind.description}</small>
                  </button>
                ))}
            </div>
          </section>
        )}
        {reason !== undefined && (
          <div role="alert" className="meridian-workflow-reason">
            {reason}
          </div>
        )}
      </div>
    </>
  );
}
