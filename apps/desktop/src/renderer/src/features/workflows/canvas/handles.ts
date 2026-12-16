import { Position } from "@xyflow/react";
import type {
  WorkflowHandleMode,
  WorkflowHandleType,
} from "@ai-sidekicks/contracts/workflow/definition/handle";

/** Distribute peers evenly along one edge. Tools connect vertically, ordinary items horizontally. */
export function workflowHandlePlacement(
  side: WorkflowHandleMode,
  type: WorkflowHandleType,
  index: number,
  count: number,
): HandlePlacement {
  const input = side === "inputs";
  const tool = type === "tool";
  const position = tool
    ? input
      ? Position.Bottom
      : Position.Top
    : input
      ? Position.Left
      : Position.Right;
  const offset = (index + 1) / (count + 1);
  const distance = `${String(100 * offset)}%`;
  return { position, offset, style: tool ? { left: distance } : { top: distance } };
}

interface HandlePlacement {
  readonly position: Position;
  readonly style: React.CSSProperties;
  readonly offset: number;
}
