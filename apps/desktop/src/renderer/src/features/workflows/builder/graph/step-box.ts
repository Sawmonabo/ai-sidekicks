import type {
  WorkflowCanvasPoint,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { widestCompactCount } from "#renderer/lib/wire/figures.js";
import { kindOf } from "../../canvas/kinds.js";
import { deriveNodeBoxSize } from "../../canvas/node-box.js";
import { nodeKindWords } from "../../words.js";
import type { StepBox } from "./StepNode.js";

/** Retain unchanged flow boxes for the lifetime of one catalog and execution snapshot. */
export class StepBoxes {
  readonly #cache = new WeakMap<WorkflowTriggerNode, StepBox>();
  readonly #countFigure = widestCompactCount();
  readonly #kinds: readonly WorkflowNodeKindSpec[];
  readonly #common: BoxLabels;
  readonly #readRun: RunReader | undefined;

  constructor(
    kinds: readonly WorkflowNodeKindSpec[],
    common: BoxLabels,
    readRun: RunReader | undefined,
  ) {
    this.#kinds = kinds;
    this.#common = common;
    this.#readRun = readRun;
  }

  /** Read the position, state and measurements for one immutable node. */
  read(node: WorkflowTriggerNode, options: BoxOptions): StepBox {
    const {
      position,
      dragging,
      selected,
      handles,
      invalid,
      packagesNotLocked,
      pinned,
      versionMark,
    } = options;
    const previous = this.#cache.get(node);
    const view = previous?.data.view ?? this.#readRun?.(node);
    const stale = options.stale && view !== undefined && view.status !== "pending";
    if (
      previous !== undefined &&
      previous.position.x === position.x &&
      previous.position.y === position.y &&
      previous.dragging === dragging &&
      previous.selected === selected &&
      previous.data.handles === handles &&
      previous.data.invalid === invalid &&
      previous.data.packagesNotLocked === packagesNotLocked &&
      previous.data.pinned === pinned &&
      previous.data.stale === stale &&
      previous.data.versionMark === versionMark
    )
      return previous;
    const kind = kindOf(this.#kinds, node);
    const size = deriveNodeBoxSize({
      kindWords: kind?.displayName ?? nodeKindWords(node.kind),
      countFigure: this.#countFigure,
      handles,
      hasExtraLine: view?.errorLine !== undefined || view?.resumeFigure !== undefined,
    });
    const box: StepBox = {
      id: node.id,
      type: "step",
      ...size,
      measured: size,
      dragging,
      position,
      selected,
      ...(versionMark === undefined
        ? {}
        : { className: `meridian-workflow-version-${versionMark.toLowerCase()}` }),
      ariaLabel: [
        view?.accessibleName ?? node.name,
        stale && "Stale",
        versionMark,
        invalid && "Needs attention",
      ]
        .filter(Boolean)
        .join(" · "),
      data: {
        ...this.#common,
        node,
        kind,
        handles,
        invalid,
        packagesNotLocked,
        view,
        stale,
        pinned,
        ...(versionMark === undefined ? {} : { versionMark }),
      },
    };
    this.#cache.set(node, box);
    return box;
  }
}

type BoxData = StepBox["data"];
type BoxLabels = Pick<BoxData, "agents" | "callbackTools" | "servers" | "rename">;
type RunReader = (node: WorkflowTriggerNode) => BoxData["view"];

interface BoxOptions extends Pick<
  BoxData,
  "handles" | "invalid" | "packagesNotLocked" | "pinned" | "stale"
> {
  readonly position: WorkflowCanvasPoint;
  readonly selected: boolean;
  readonly dragging: boolean;
  readonly versionMark: string | undefined;
}
