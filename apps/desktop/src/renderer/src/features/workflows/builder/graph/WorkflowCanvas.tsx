import { useEditorKeys } from "../hooks/useEditorKeys.js";
import { useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  Background,
  getViewportForBounds,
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
import { GraphControls } from "../../canvas/GraphControls.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { mcpBindingKeyOf } from "#renderer/lib/mcp/binding.js";
import { toolLabels } from "#renderer/lib/tool-labels.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { matchesApplicationKey } from "#renderer/registries/keybindings/chord.js";
import { readWorkflowSelection } from "#renderer/services/workflow-input.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { tokenReference } from "#renderer/styles/tokens.js";
import { useRunTimesNow } from "../../hooks/useRunTimesNow.js";
import { WORKFLOW_CANVAS_MEASURES } from "../../canvas/measures.js";
import { StepBoxes } from "./step-box.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useInViewMarks } from "../../runs/hooks/useInViewMarks.js";
import { flowingEdgeIds, runNodeReader } from "../../runs/page/graph/node-views.js";
import type { PartialExecution } from "../../hooks/useWorkflowStart.js";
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
import { Connect } from "./Connect.js";
import { Move } from "./Move.js";
import { LinkEdge, type CanvasLink } from "./LinkEdge.js";
import { KindLabel, Palette, KIND_DRAG_TYPE } from "./Palette.js";
import { GRID, pasteSelection, selectionOf } from "./selection.js";
import { StepNode, type StepBox } from "./StepNode.js";
import { ResizeNote, StickyNote, type CanvasNote } from "./StickyNote.js";

interface CanvasProps {
  readonly comparison: VersionComparison | undefined;
  readonly askSave: (() => void) | undefined;
  readonly kinds: WorkflowNodeKindSpec[];
  readonly editing: WorkflowEditing;
  readonly run: WorkflowRunReadResponse | undefined;
  readonly runDocument: WorkflowDocument | undefined;
  readonly dirty: ReadonlySet<WorkflowNodeId> | undefined;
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
  const actions = useDrawOverlayScrollbar<HTMLDivElement>();
  const flow = useReactFlow<Box, CanvasLink>();
  const locale = useClockLocale();
  const nodes = workflowNodes(document);
  const steps = run?.steps;
  const nowMs = useRunTimesNow({
    drawn: [steps],
    isTicking: false,
    namesDays: steps?.some((step) => step.resumeAt !== undefined) === true,
    isPartOfDayShown: false,
  });
  const readRun = useMemo(
    () =>
      runDocument === undefined || steps === undefined
        ? undefined
        : runNodeReader(runDocument, steps, nowMs, locale),
    [runDocument, steps, nowMs, locale],
  );
  const flowing = useMemo(
    () =>
      runDocument === undefined || steps === undefined
        ? new Set<string>()
        : flowingEdgeIds(runDocument, steps),
    [runDocument, steps],
  );
  const previousEdges = useMemo(
    () => new Map(runDocument?.edges.map((edge) => [edge.id, edge])),
    [runDocument],
  );
  const counts = useMemo(
    () => new Map(run?.edgeItemCounts.map((row) => [row.edgeId, row.itemCount])),
    [run?.edgeItemCounts],
  );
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
  const selectedLink =
    editable && selection.size === 0 && links.size === 1
      ? document.edges.find((edge) => links.has(edge.id))
      : undefined;
  const source =
    selectedLink === undefined ? selected : nodes.find((node) => node.id === selectedLink.source);
  const disabled = new Set(nodes.filter((node) => node.disabled).map((node) => node.id));
  const unresolvedPackages = useMemo(
    () => new Set(editing.saved?.packageWarnings.map((warning) => warning.nodeId)),
    [editing.saved],
  );
  const invalid = useMemo(
    () => new Set(editing.issues.flatMap((issue) => issue.nodeIds)),
    [editing.issues],
  );
  const rename = useLatestRef<NonNullable<StepBox["data"]["rename"]>>((node, name) => {
    if (!editable || !nodes.includes(node)) return;
    change(replaceNode(document, { ...node, name }), `Renamed ${node.name} to ${name}`);
  });
  const agents = editing.agents;
  const stepBoxes = useMemo(
    () =>
      new StepBoxes(
        kinds,
        {
          agents,
          callbackTools,
          servers,
          ...(editable
            ? {
                rename: (node: StepBox["data"]["node"], name: string) => rename.current(node, name),
              }
            : {}),
        },
        readRun,
      ),
    [agents, callbackTools, servers, kinds, editable, rename, readRun],
  );
  const boxes: Box[] = nodes.map((node) =>
    stepBoxes.read(node, {
      handles: graph.nodeHandles[node.id],
      stale: dirty?.has(node.id) === true,
      selected: comparison === undefined ? selection.has(node.id) : comparison.selected === node.id,
      versionMark: comparison?.pairs.get(node.id)?.mark,
      dragging: moving.has(node.id),
      position: moving.get(node.id) ?? layout?.nodes[node.id] ?? { x: 0, y: 0 },
      invalid: editable && invalid.has(node.id),
      packagesNotLocked: editable && unresolvedPackages.has(node.id),
      pinned: document.pinData?.[node.id] !== undefined,
    }),
  );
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
  const selectedNote =
    editable && selected === undefined && selection.size === 1
      ? boxes.find((box) => box.selected)
      : undefined;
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
  const inspectedPosition = inspectedId === undefined ? undefined : layout?.nodes[inspectedId];
  useLayoutEffect(() => {
    if (inspectedId !== undefined && viewportInitialized) reveal(inspectedId);
  }, [
    inspectedId,
    inspectedPosition?.x,
    inspectedPosition?.y,
    viewportInitialized,
    canvasWidth,
    canvasHeight,
  ]);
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
  function connect(link: Connection, replace?: string): boolean {
    const edge = wireEdge(link, replace ?? newConnection.current ?? crypto.randomUUID());
    newConnection.current = undefined;
    const issue = connectionIssue(graph, edge);
    setReason(issue);
    if (issue !== undefined) return false;
    change(
      { ...document, edges: [...document.edges.filter((row) => row.id !== replace), edge] },
      "Connected nodes",
    );
    return true;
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
  function nudge(ids: ReadonlySet<string>, x: number, y: number): void {
    const positions = new Map<string, WorkflowCanvasPoint>();
    for (const box of boxes) {
      if (ids.has(box.id))
        positions.set(box.id, { x: box.position.x + GRID * x, y: box.position.y + GRID * y });
    }
    if (positions.size > 0) move(positions);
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
    return () => nudge(new Set([box.id]), act.x, act.y);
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
            <GraphControls
              fit={FIT_OPTIONS}
              addNote={
                editable
                  ? () => {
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
                    }
                  : undefined
              }
            />
            {boxes.length > 0 && <MiniMap pannable zoomable />}
            {editable && (selection.size > 0 || selectedLink !== undefined) && (
              <Panel position="top-center" className="meridian-workflow-selection">
                <div ref={actions} className="meridian-workflow-line nowheel">
                  {selection.size > 0 && (
                    <Move
                      nodes={nodes}
                      notes={layout?.notes ?? []}
                      selected={selection}
                      add={(id) => editing.updateSelection("nodes", [{ id, selected: true }])}
                      nudge={(x, y) => nudge(selection, x, y)}
                    />
                  )}
                  {selectedNote?.type === "note" && <ResizeNote {...selectedNote.data} />}
                  {source !== undefined && (
                    <Connect
                      key={selectedLink?.id ?? source.id}
                      source={source}
                      {...(selectedLink ? { replace: selectedLink } : {})}
                      nodes={nodes}
                      graph={graph}
                      connect={connect}
                      add={(connection) => {
                        setReason(undefined);
                        setPlacement({ point: center(), connection });
                      }}
                    />
                  )}
                  {selected === undefined ? (
                    <ActionButton tone="raised" onClick={editing.deleteSelection}>
                      Delete
                    </ActionButton>
                  ) : (
                    <>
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
                                replaceNode(document, {
                                  ...selected,
                                  disabled: !selected.disabled,
                                }),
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
