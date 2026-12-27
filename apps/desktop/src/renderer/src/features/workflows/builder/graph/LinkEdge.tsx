import {
  BaseEdge,
  EdgeLabelRenderer,
  getBezierPath,
  type Edge,
  type EdgeProps,
} from "@xyflow/react";
import type { WorkflowCanvasPoint } from "@ai-sidekicks/contracts/workflow/definition/document";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { ItemCount } from "../../canvas/ItemCount.js";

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
      {data === undefined ? (
        props.label !== undefined && (
          <EdgeLabelRenderer>
            <span
              className="meridian-workflow-version-edge"
              style={{
                transform: `translate(-50%, -50%) translate(${x}px, ${y}px)`,
                ...props.labelStyle,
              }}
            >
              {props.label}
            </span>
          </EdgeLabelRenderer>
        )
      ) : (
        <EdgeLabelRenderer>
          <div
            className="meridian-workflow-midpoint nodrag nopan"
            style={{ transform: `translate(-50%, -50%) translate(${x}px, ${y}px)` }}
            data-selected={props.selected}
          >
            {data.count !== undefined && <ItemCount count={data.count} />}
            <HoverLabel text="Insert node" textRole="name">
              <button
                type="button"
                onClick={() => {
                  data.split({ x, y });
                }}
              >
                <Glyph name="plus" />
              </button>
            </HoverLabel>
            <HoverLabel text="Delete connection" textRole="name">
              <button type="button" onClick={data.remove}>
                <Glyph name="trash" />
              </button>
            </HoverLabel>
          </div>
        </EdgeLabelRenderer>
      )}
    </>
  );
}
