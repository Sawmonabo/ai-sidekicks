import {
  BaseEdge,
  EdgeLabelRenderer,
  getBezierPath,
  type Edge,
  type EdgeProps,
} from "@xyflow/react";
import type { WorkflowCanvasPoint } from "@ai-sidekicks/contracts/workflow/definition/document";
import { formatCompactCount } from "#renderer/lib/wire/figures.js";

/** A link's midpoint can open the palette and insert one intervening node. */
export type CanvasLink = Edge<
  {
    readonly count: number | undefined;
    readonly split: (point: WorkflowCanvasPoint) => void;
    readonly remove: () => void;
  },
  "link"
>;

/** Each connection's actions sit at the curve's actual midpoint in flow coordinates. */
export function LinkEdge(props: EdgeProps<CanvasLink>): React.JSX.Element {
  const [path, x, y] = getBezierPath(props);
  const { data } = props;
  return (
    <>
      <BaseEdge
        id={props.id}
        path={path}
        {...(props.markerEnd === undefined ? {} : { markerEnd: props.markerEnd })}
        style={props.style}
      />
      <EdgeLabelRenderer>
        <div
          className="meridian-workflow-midpoint nodrag nopan"
          style={{ transform: `translate(-50%, -50%) translate(${x}px, ${y}px)` }}
          data-selected={props.selected}
        >
          {data?.count !== undefined && <span>{formatCompactCount(data.count)}</span>}
          <button
            type="button"
            aria-label="Insert node"
            onClick={() => {
              data?.split({ x, y });
            }}
          >
            +
          </button>
          <button type="button" aria-label="Delete connection" onClick={data?.remove}>
            ×
          </button>
        </div>
      </EdgeLabelRenderer>
    </>
  );
}
