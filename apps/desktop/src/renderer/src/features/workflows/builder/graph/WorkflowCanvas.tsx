import { useEditorKeys } from "../hooks/useEditorKeys.js";
import { useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  Background,
  ControlButton,
  getViewportForBounds,
  Controls,
  MarkerType,
  MiniMap,
  Panel,
  ReactFlow,
  SelectionMode,
  useReactFlow,
  useStore,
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
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { mcpBindingKeyOf } from "#renderer/lib/mcp/binding.js";
import { toolLabels } from "#renderer/lib/tool-labels.js";
import { widestCompactCount } from "#renderer/lib/wire/figures.js";
import { matchesApplicationKey } from "#renderer/registries/keybindings/chord.js";
import { readWorkflowSelection } from "#renderer/services/workflow-input.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { tokenReference } from "#renderer/styles/tokens.js";
import { kindOf } from "../../canvas/kinds.js";
import { WORKFLOW_CANVAS_MEASURES } from "../../canvas/measures.js";
import { deriveNodeBoxSize } from "../../canvas/node-box.js";
import { ActionButton } from "../../components/ActionButton.js";
import type { WorkflowReadSources } from "../../reading.js";
import { useInViewMarks } from "../../runs/hooks/useInViewMarks.js";
import { flowingEdgeIds, runGraphNodeViews } from "../../runs/page/graph/node-views.js";
import type { PartialExecution } from "../../hooks/useWorkflowStart.js";
import { nodeKindWords } from "../../words.js";
import { workflowNodes } from "../../canvas/nodes.js";
import { mcpToolLabels } from "../parameters.js";
import type { VersionComparison } from "../versions/useVersions.js";
import { replaceNode, sameConnection } from "../document.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";
import {
  connectionIssue,
  connectionPorts,
  insertKind,
  matchingKinds,
  wireEdge,
  type Placement,
} from "./connection.js";
import { LinkEdge, type CanvasLink } from "./LinkEdge.js";
import { KindLabel, Palette, KIND_DRAG_TYPE } from "./Palette.js";
import { GRID, pasteSelection, selectionOf } from "./selection.js";
import { StepNode, type StepBox } from "./StepNode.js";
import { StickyNote, type CanvasNote } from "./StickyNote.js";

interface CanvasProps {
  readonly comparison: VersionComparison | undefined;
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
const FIT_OPTIONS = { maxZoom: 1 };

/** Draw and edit the workflow in the viewport shared with the builder toolbar. */
export function WorkflowCanvas({
  comparison,
  editing,
  kinds,
  run,
  runDocument,
  dirty,
  sources,
  startRun,
  askSave,
}: CanvasProps): React.JSX.Element {
  const { change, select, report } = editing;
  const { document, graph } = comparison ?? editing;
  const selected = comparison === undefined ? editing.selected : undefined;
  const editable = comparison === undefined;
  const { connectionRefusal: reason, showConnectionRefusal: setReason } = editing;
  const { layout, trigger } = document;
  const [placement, setPlacement] = useState<Placement>();
  const { nodes: selection, edges: links } = editing.selection;
  const [moving, setMoving] = useState(new Map<string, WorkflowCanvasPoint>());
  const reconnect = useRef<string | undefined>(undefined);
  const newConnection = useRef<string | undefined>(undefined);
  const didReconnect = useRef(false);
  const root = useRef<HTMLDivElement>(null);
  const mark = useInViewMarks();
  const cards = useDrawOverlayScrollbar<HTMLDivElement>();
  const flow = useReactFlow<Box, CanvasLink>();
  const locale = useClockLocale();
  const countFigure = useMemo(() => widestCompactCount(), []);
  const nodes = workflowNodes(document);
  const status =
    run === undefined ? [] : runGraphNodeViews(nodes, run.steps, sources.clock.now(), locale);
  const views = new Map(status.map((view) => [view.node.id, view]));
  const flowing =
    runDocument === undefined || run === undefined
      ? new Set<string>()
      : flowingEdgeIds(runDocument, run.steps);
  const previousEdges = new Map(runDocument?.edges.map((edge) => [edge.id, edge]));
  const counts = new Map(run?.edgeItemCounts.map((row) => [row.edgeId, row.itemCount]));
  const catalog = editing.callbackTools.state;
  const callbackTools = useMemo(
    () => toolLabels(catalog.kind === "loaded" ? catalog.value : []),
    [catalog],
  );
  const inventory = editing.toolInventory.state;
  const servers = useMemo(() => {
    const labels = new Map<string, ReadonlyMap<string, string>>();
    if (inventory.kind === "loaded") {
      for (const server of inventory.value.servers) {
        if (!server.bindingStoreUnavailable && server.tools)
          labels.set(mcpBindingKeyOf(server), mcpToolLabels(server.tools));
      }
    }
    return labels;
  }, [inventory]);
  const disabled = new Set(nodes.filter((node) => node.disabled).map((node) => node.id));
  const unresolvedPackages = useMemo(
    () => new Set(editing.saved?.packageWarnings.map((warning) => warning.nodeId)),
    [editing.saved],
  );
  const invalid = useMemo(
    () => new Set(editing.issues.flatMap((issue) => issue.nodeIds)),
    [editing.issues],
  );
  const boxes: Box[] = nodes.map((node) => {
    const versionMark = comparison?.pairs.get(node.id)?.mark;
    const kind = kindOf(kinds, node);
    const handles = graph.nodeHandles[node.id];
    const view = views.get(node.id);
    const stale = dirty?.has(node.id) === true && view !== undefined && view.status !== "pending";
    const size = deriveNodeBoxSize({
      kindWords: kind?.displayName ?? nodeKindWords(node.kind),
      countFigure,
      handles,
      hasExtraLine: view?.errorLine !== undefined || view?.resumeFigure !== undefined,
    });
    return {
      id: node.id,
      type: "step",
      ...size,
      measured: size,
      dragging: moving.has(node.id),
      position: moving.get(node.id) ?? layout?.nodes[node.id] ?? { x: 0, y: 0 },
      selected: comparison === undefined ? selection.has(node.id) : comparison.selected === node.id,
      ...(versionMark === undefined
        ? {}
        : { className: `meridian-workflow-version-${versionMark.toLowerCase()}` }),
      ariaLabel: [
        view?.accessibleName ?? node.name,
        stale && "Stale",
        versionMark,
        editable && invalid.has(node.id) && "Needs attention",
      ]
        .filter(Boolean)
        .join(" · "),
      data: {
        node,
        kind,
        handles,
        invalid: editable && invalid.has(node.id),
        packagesNotLocked: editable && unresolvedPackages.has(node.id),
        agents: editing.agents,
        callbackTools,
        servers,
        view,
        stale,
        pinned: document.pinData?.[node.id] !== undefined,
        ...(versionMark === undefined ? {} : { versionMark }),
        ...(editable
          ? {
              rename: (name: string) => {
                change(replaceNode(document, { ...node, name }), `Renamed ${node.name} to ${name}`);
              },
            }
          : {}),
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
      measured: { width: note.width, height: note.height },
      dragging: moving.has(note.id),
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
  // Deleting a dragged node unmounts its drag handler before the final position change.
  // Drop the whole gesture so Undo restores only positions saved in the document.
  if (moving.size > 0 && boxes.filter((box) => moving.has(box.id)).length !== moving.size) {
    setMoving(new Map());
  }
  // Fit a loaded graph once. A first insertion opens the inspector and changes the available area.
  const [fitOnOpen] = useState(() => layout?.viewport === undefined && boxes.length > 0);
  const inspectedId =
    comparison !== undefined
      ? nodes.find((node) => node.id === comparison.selected)?.id
      : editing.inspectorOpen && moving.size === 0
        ? selected?.id
        : undefined;
  const { viewportInitialized } = flow;
  const canvasWidth = useStore((state) => state.width);
  const canvasHeight = useStore((state) => state.height);
  const minZoom = useStore((state) => state.minZoom);
  // The inspector can open at drag start. Wait for the drop before revealing a clipped step.
  const reveal = useEffectEvent((id: WorkflowNodeId) => {
    const box = boxes.find((node) => node.id === id);
    const canvas = root.current;
    if (canvas === null || box?.width === undefined || box.height === undefined) return;
    const { x, y, zoom } = flow.getViewport();
    const left = box.position.x * zoom + x;
    const top = box.position.y * zoom + y;
    const right = left + box.width * zoom;
    const bottom = top + box.height * zoom;
    const origin = canvas.getBoundingClientRect();
    // The inspector changes the bounds before the graph's resize observer runs.
    if (origin.width === 0 || origin.height === 0) return;
    let overlapsPanel = false;
    let topSpace = GRID;
    let bottomSpace = GRID;
    for (const panel of canvas.querySelectorAll(".react-flow__panel")) {
      const rect = panel.getBoundingClientRect();
      // A clipped step may move across the canvas when centered. Reserve both edges then.
      if (
        rect.right > origin.left + left &&
        rect.left < origin.left + right &&
        rect.bottom + GRID > origin.top + top &&
        rect.top - GRID < origin.top + bottom
      )
        overlapsPanel = true;
      if (panel.classList.contains("top"))
        topSpace = Math.max(topSpace, rect.bottom - origin.top + GRID);
      if (panel.classList.contains("bottom"))
        bottomSpace = Math.max(bottomSpace, origin.bottom - rect.top + GRID);
    }
    if (
      !overlapsPanel &&
      left >= GRID &&
      top >= GRID &&
      right <= origin.width - GRID &&
      bottom <= origin.height - GRID
    )
      return;
    const bounds = { ...box.position, width: box.width, height: box.height };
    void flow.setViewport(
      getViewportForBounds(bounds, origin.width, origin.height, minZoom, zoom, {
        x: `${GRID}px`,
        top: `${topSpace}px`,
        bottom: `${bottomSpace}px`,
      }),
    );
  });
  useLayoutEffect(() => {
    if (inspectedId !== undefined && viewportInitialized) reveal(inspectedId);
  }, [inspectedId, viewportInitialized, canvasWidth, canvasHeight]);
  const edges: CanvasLink[] = [];
  for (const edge of document.edges) {
    const { input, output } = connectionPorts(graph, edge);
    if (input === undefined || output === undefined) continue;
    if (comparison !== undefined) {
      const removed = comparison.removed.has(edge);
      const added = !removed && comparison.added.has(edge.id);
      const label = removed ? "Removed" : added ? "Added" : undefined;
      const color = tokenReference(added ? "diff-insert-sign" : "edge-strong");
      const from = comparison.pairs.get(edge.source);
      const to = comparison.pairs.get(edge.target);
      edges.push({
        ...edge,
        id: `${removed ? "removed" : "current"}-${edge.id}`,
        type: "link",
        ...(label === undefined
          ? {}
          : {
              label,
              labelStyle: { color: added ? color : tokenReference("text-muted") },
              ariaLabel: `${label} connection from ${(removed ? from?.before : from?.after)?.name ?? edge.source} to ${(removed ? to?.before : to?.after)?.name ?? edge.target}`,
            }),
        markerEnd: { type: MarkerType.ArrowClosed, color },
        style: { stroke: color, ...(removed ? { opacity: 0.45, strokeDasharray: "5 4" } : {}) },
      });
      continue;
    }
    const carriesData = output.type === "main" && sameConnection(previousEdges.get(edge.id), edge);
    edges.push({
      ...edge,
      type: "link",
      animated: carriesData && flowing.has(edge.id),
      selected: links.has(edge.id),
      className:
        disabled.has(edge.source) || disabled.has(edge.target)
          ? "meridian-workflow-edge--disabled"
          : "",
      markerEnd: { type: MarkerType.ArrowClosed, color: tokenReference("edge-strong") },
      data: {
        count: carriesData ? (counts.get(edge.id) ?? 0) : undefined,
        split: (point) => {
          setPlacement({ point, connection: edge });
        },
        remove: () => editing.disconnect(edge.id),
      },
    });
  }
  const palette = editable ? matchingKinds(kinds, graph, undefined) : [];
  const menu =
    placement === undefined
      ? undefined
      : {
          anchor: {
            getBoundingClientRect: () =>
              DOMRect.fromRect(flow.flowToScreenPosition(placement.point)),
          },
          kinds: matchingKinds(kinds, graph, placement.connection),
          choose: (spec: WorkflowNodeKindSpec) => pick(spec, placement),
          dismiss: () => setPlacement(undefined),
        };
  function dropPoint(event: MouseEvent | TouchEvent): WorkflowCanvasPoint | undefined {
    const pointer = "changedTouches" in event ? event.changedTouches[0] : event;
    const canvas = root.current;
    if (pointer === undefined || canvas === null) return undefined;
    const { clientX: x, clientY: y } = pointer;
    const target = canvas.ownerDocument.elementFromPoint(x, y);
    if (!target?.classList.contains("react-flow__pane") || !canvas.contains(target))
      return undefined;
    return flow.screenToFlowPosition({ x, y }, { snapToGrid: true });
  }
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
  function pick(spec: WorkflowNodeKindSpec, where: Placement = { point: center() }): void {
    try {
      const result = insertKind(document, graph, spec, where);
      change(result.document, `Added ${spec.displayName}`, `${result.nodeId}/placement`);
      select([result.nodeId]);
      root.current?.focus();
      setPlacement(undefined);
      setReason(undefined);
    } catch (error: unknown) {
      report(error instanceof Error ? error.message : "Couldn’t add this node.");
    }
  }
  function connect(link: Connection, replace?: string): void {
    const edge = wireEdge(link, replace ?? newConnection.current ?? crypto.randomUUID());
    newConnection.current = undefined;
    const issue = connectionIssue(graph, edge);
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
    if (!editable) return;
    const moved = new Map<string, WorkflowCanvasPoint>();
    let commit = false;
    for (const item of changes) {
      if (item.type === "position" && item.position !== undefined && item.dragging !== undefined) {
        moved.set(item.id, item.position);
        if (item.dragging === false) commit = true;
      }
    }
    editing.updateSelection(
      "nodes",
      changes.filter((item) => item.type === "select"),
    );
    if (commit) move(moved);
    else if (moved.size > 0) setMoving(moved);
  }
  function keys(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (isEditableTarget(event.target)) return;
    const id = (event.target as HTMLElement).closest<HTMLElement>(".react-flow__node")?.dataset[
      "id"
    ];
    if (comparison !== undefined) {
      if ((event.key === "Enter" || event.key === " ") && id !== undefined) {
        event.preventDefault();
        comparison.select(id);
      }
      return;
    }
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
    if (matchesApplicationKey(event.nativeEvent, "a")) {
      event.preventDefault();
      select(boxes.map((box) => box.id));
      return;
    }
  }
  useEditorKeys((act) => {
    if (!editable) return undefined;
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
      {editable && <Palette kinds={palette} choose={pick} menu={menu} />}
      <div
        className="meridian-workflow-canvas"
        style={WORKFLOW_CANVAS_MEASURES}
        ref={root}
        tabIndex={-1}
        onKeyDown={keys}
        onCopy={(event) => {
          if (editable && !isEditableTarget(event.target) && selection.size > 0) {
            event.preventDefault();
            event.clipboardData.setData(
              "text/plain",
              JSON.stringify(selectionOf(document, selection)),
            );
          }
        }}
        onPaste={(event) => {
          if (!editable || isEditableTarget(event.target)) return;
          event.preventDefault();
          paste(event.clipboardData.getData("text/plain"));
        }}
        onDragOver={(event) => {
          if (editable && event.dataTransfer.types.includes(KIND_DRAG_TYPE)) {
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
          const point = flow.screenToFlowPosition(
            { x: event.clientX, y: event.clientY },
            { snapToGrid: true },
          );
          pick(spec, { point });
        }}
      >
        <div ref={mark} className="meridian-workflow-drawing">
          <ReactFlow<Box, CanvasLink>
            aria-label="Workflow graph"
            nodes={boxes}
            nodesDraggable={editable}
            nodesConnectable={editable}
            edgesReconnectable={editable}
            elementsSelectable={editable}
            edgesFocusable
            edges={edges}
            nodeTypes={NODE_TYPES}
            edgeTypes={EDGE_TYPES}
            {...(layout?.viewport === undefined ? {} : { defaultViewport: layout.viewport })}
            fitView={fitOnOpen}
            fitViewOptions={FIT_OPTIONS}
            onNodeDragStart={(_event, _node, dragged) => {
              setMoving(new Map(dragged.map(({ id, position }) => [id, position])));
            }}
            onNodeDragStop={() => {
              setMoving(new Map());
            }}
            onNodesChange={onNodesChange}
            onEdgesChange={(changes) => {
              if (!editable) return;
              editing.updateSelection(
                "edges",
                changes.filter((item) => item.type === "select"),
              );
            }}
            onMoveEnd={(_event, next) => {
              if (editable && _event !== null)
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
              if (comparison !== undefined) comparison.select(node.id);
              else if (node.type === "step") editing.setInspectorOpen(true);
            }}
            onPaneClick={() => {
              if (!editable) return;
              select([]);
              setPlacement(undefined);
              setReason(undefined);
            }}
            onConnect={(connection) => {
              connect(connection);
            }}
            onConnectStart={() => {
              setPlacement(undefined);
              setReason(undefined);
            }}
            onConnectEnd={(event, state) => {
              const from = state.fromHandle;
              if (from !== null && from.type === state.toHandle?.type)
                setReason("Connect an output to an input.");
              if (reconnect.current !== undefined || state.toHandle !== null || from?.id == null)
                return;
              const point = dropPoint(event);
              if (point === undefined) return;
              const id = from.nodeId as WorkflowNodeId;
              setReason(undefined);
              setPlacement({
                point,
                connection:
                  from.type === "source"
                    ? { source: id, sourceHandle: from.id }
                    : { target: id, targetHandle: from.id },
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
            onReconnectEnd={(event, edge, _handle, state) => {
              if (
                !didReconnect.current &&
                state.toHandle === null &&
                dropPoint(event) !== undefined
              )
                edge.data?.remove();
              reconnect.current = undefined;
            }}
            isValidConnection={(connection) => {
              newConnection.current ??= crypto.randomUUID();
              const edge = wireEdge(connection, reconnect.current ?? newConnection.current);
              const issue = connectionIssue(graph, edge);
              setReason(issue);
              return issue === undefined;
            }}
            nodesFocusable
            disableKeyboardA11y
            deleteKeyCode={null}
            multiSelectionKeyCode="Shift"
            selectionKeyCode={null}
            selectionMode={SelectionMode.Partial}
            selectionOnDrag={editable}
            panOnScroll
            zoomOnScroll={false}
            zoomActivationKeyCode={HOST_KEYBOARD_CONVENTION.applicationModifier}
            panOnDrag={[1]}
            panActivationKeyCode="Space"
            snapToGrid
            snapGrid={GRID_SIZE}
            onlyRenderVisibleElements={boxes.length > 150}
            colorMode="light"
          >
            <Background gap={GRID / 2} />
            <Controls showInteractive={false} fitViewOptions={FIT_OPTIONS}>
              {editable && (
                <HoverLabel text="Add a note" textRole="name" side="right">
                  <ControlButton
                    type="button"
                    className="meridian-workflow-add-note"
                    onClick={() => {
                      const id = crypto.randomUUID();
                      const note = {
                        id,
                        text: "",
                        ...center(),
                        width: GRID * 13,
                        height: GRID * 8,
                      };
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
                    <Glyph name="artifact" />
                  </ControlButton>
                </HoverLabel>
              )}
            </Controls>
            {boxes.length > 0 && <MiniMap pannable zoomable />}
            {selected !== undefined && (
              <Panel position="top-center" className="meridian-workflow-selection">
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
                    <>
                      <ActionButton
                        tone="raised"
                        onClick={() => {
                          change(
                            replaceNode(document, { ...selected, disabled: !selected.disabled }),
                          );
                        }}
                      >
                        {selected.disabled ? "Enable" : "Disable"}
                      </ActionButton>
                      <ActionButton
                        tone="raised"
                        onClick={() => {
                          editing.setInspectorOpen(true);
                        }}
                      >
                        Open inspector
                      </ActionButton>
                      <ActionButton tone="raised" onClick={editing.deleteSelection}>
                        Delete
                      </ActionButton>
                    </>
                  )}
                </div>
              </Panel>
            )}
          </ReactFlow>
        </div>
        {boxes.length === 0 && placement === undefined && (
          <section className="meridian-workflow-triggers" ref={cards}>
            <h2>Pick a trigger</h2>
            <p>Every workflow starts with one trigger</p>
            <div>
              {kinds
                .filter((kind) => kind.category === "trigger")
                .map((kind) => (
                  <button
                    type="button"
                    className="meridian-workflow-kind"
                    data-workflow-category={kind.category}
                    key={kind.kind}
                    onClick={() => {
                      pick(kind);
                    }}
                  >
                    <KindLabel spec={kind} />
                  </button>
                ))}
            </div>
          </section>
        )}
      </div>
    </>
  );
}
