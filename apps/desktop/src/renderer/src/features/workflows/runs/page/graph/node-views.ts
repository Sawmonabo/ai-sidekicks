// What the run graph shows about each node, read from the document and the run's steps: the
// state its ring carries, whether that ring is amber, whether the node is disabled, the item
// count of its first output, the failure line with its failing item, the words a screen reader
// hears, which node is live and which edges a run is flowing through. Pure and free of the graph
// library, so the page's own chunk can read it without pulling the canvas in.

import type {
  WorkflowDocument,
  WorkflowNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { parseWorkflowHandle } from "@ai-sidekicks/contracts/workflow/definition/handle-parsing";
import type {
  WorkflowStepStatus,
  WorkflowWaitCause,
} from "@ai-sidekicks/contracts/workflow/run/status";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowEdgeItemCount } from "@ai-sidekicks/contracts/workflow/run/records";

import { formatCount, formatDayClock } from "#renderer/lib/wire/figures.js";
import { joinFigureSentence, type FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import type { DayClockFigureProps } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { isLaterStep, isPersonWaitCause } from "../../steps.js";
import {
  STEP_STATUS_WORDS,
  WAIT_CAUSE_WORDS,
  itemCountWords,
} from "#renderer/features/workflows/words.js";

/** One node as the run draws it: its own document fields and the state of its latest step. */
export interface RunGraphNodeView {
  readonly node: WorkflowNode;
  /** The latest step's status; a node with no step yet is `pending`, which reads `Idle`. */
  readonly status: WorkflowStepStatus;
  /** What a waiting step waits on; absent on every other state. */
  readonly waitCause: WorkflowWaitCause | undefined;
  /** True only on a step waiting on a person, the one state whose ring is amber. */
  readonly isWaitingOnPerson: boolean;
  /** True on a node the document disables, whose input the engine passes straight through. */
  readonly isDisabled: boolean;
  /** `Attempt 2` on a node whose latest step is a retry; absent on a first attempt. */
  readonly attemptWords: readonly FigureSentencePart[] | undefined;
  /** How many items left the node's first output, once its latest step ran through. */
  readonly outputCount: number | undefined;
  /**
   * The failure's first line, verbatim, after the failing item where the error names one
   * (`Item 2 · The summary came back empty`); present only on a failed node that carries either.
   */
  readonly errorLine: readonly FigureSentencePart[] | undefined;
  /**
   * The instant a waiting step resumes itself, drawn `Resumes at 6:00 AM` or `Resumes at Tomorrow
   * 6:00 AM`, where one is armed.
   */
  readonly resumeFigure: DayClockFigureProps | undefined;
  /** What the ring says in words, such as `Failed` or `Waiting on an approval`. */
  readonly stateWords: string;
  /** The node's accessible name: every line it draws, such as `Summarize · Failed · Attempt 2`. */
  readonly accessibleName: string;
}

/** The words a node's resume instant follows, on the box and in its accessible name. */
export const RUN_GRAPH_RESUME_WORDS = "Resumes at";

/** Whether a step in each status is live: doing something or held, and not finished. */
const IS_LIVE_STATUS: Readonly<Record<WorkflowStepStatus, boolean>> = {
  pending: false,
  running: true,
  waiting: true,
  waitingMemory: true,
  succeeded: false,
  failed: false,
  stopped: false,
  skipped: false,
  canceled: false,
};

/**
 * Whether a step in each status ran through to an output of its own: a success, or a skip,
 * which passes a disabled node's input on or hands on no items.
 */
const HAS_OWN_OUTPUT: Readonly<Record<WorkflowStepStatus, boolean>> = {
  pending: false,
  running: false,
  waiting: false,
  waitingMemory: false,
  succeeded: true,
  failed: false,
  stopped: false,
  skipped: true,
  canceled: false,
};

/**
 * Every node of the document, the trigger first, each carrying the state of its latest step.
 *
 * A node's latest step is the one with the highest `executionIndex` among its steps, so a node
 * that ran in a loop shows its last pass and a retried node its last attempt. A resume instant's
 * day is counted from `nowMs`, and the instant is written in `locale`. The builder can supply its
 * edited nodes for labels while output counts still follow the connections that ran.
 */
export function runGraphNodeViews(
  document: WorkflowDocument,
  steps: readonly WorkflowStep[],
  edgeItemCounts: readonly WorkflowEdgeItemCount[],
  nowMs: number,
  locale: string,
  nodes: readonly WorkflowNode[] = [document.trigger, ...document.nodes],
): readonly RunGraphNodeView[] {
  const latestByNode = latestStepByNode(steps);
  const firstOutputCounts = firstOutputItemCounts(document, edgeItemCounts);
  return nodes.map((node) =>
    nodeView(node, latestByNode.get(node.id), firstOutputCounts.get(node.id), nowMs, locale),
  );
}

/**
 * The node whose step is live: of the steps running, waiting or held for memory, the latest by
 * execution order. Absent once the run has nothing live, which is when the graph fits whole.
 */
export function liveNodeId(steps: readonly WorkflowStep[]): string | undefined {
  let live: WorkflowStep | undefined;
  for (const step of steps) {
    if (IS_LIVE_STATUS[step.status] && isLaterStep(step, live)) {
      live = step;
    }
  }
  return live?.nodeId;
}

/**
 * The edges a run is flowing through: each edge into a node whose latest step is running, from
 * a node that step's recorded sources name, so a join fed by one branch flows only on that one.
 */
export function flowingEdgeIds(
  document: WorkflowDocument,
  steps: readonly WorkflowStep[],
): ReadonlySet<string> {
  const sourcesByRunningNode = new Map<string, ReadonlySet<string>>();
  for (const step of latestStepByNode(steps).values()) {
    if (step.status === "running") {
      const sourceNodeIds = step.source.flatMap((source) => (source === null ? [] : source.nodeId));
      sourcesByRunningNode.set(step.nodeId, new Set(sourceNodeIds));
    }
  }
  return new Set(
    document.edges
      .filter((edge) => sourcesByRunningNode.get(edge.target)?.has(edge.source) === true)
      .map((edge) => edge.id),
  );
}

/** The latest pass for each node shown on the graph, including reused steps. */
export function latestStepByNode(steps: readonly WorkflowStep[]): Map<string, WorkflowStep> {
  const latest = new Map<string, WorkflowStep>();
  for (const step of steps) {
    if (isLaterStep(step, latest.get(step.nodeId))) {
      latest.set(step.nodeId, step);
    }
  }
  return latest;
}

/**
 * Each node's first-output count, read off an edge leaving its first output handle: every edge
 * off one handle carries the same count, summed over every pass, and an edge nothing went
 * through carries 0, as the edge itself reads.
 */
function firstOutputItemCounts(
  document: WorkflowDocument,
  edgeItemCounts: readonly WorkflowEdgeItemCount[],
): ReadonlyMap<string, number> {
  const countByEdge = new Map(edgeItemCounts.map((entry) => [entry.edgeId, entry.itemCount]));
  const counts = new Map<string, number>();
  for (const edge of document.edges) {
    if (isFirstOutputHandle(edge.sourceHandle)) {
      counts.set(edge.source, countByEdge.get(edge.id) ?? 0);
    }
  }
  return counts;
}

// A handle id that reads as written, not by the parse's fallback, naming the first main output.
function isFirstOutputHandle(handleId: string): boolean {
  const handle = parseWorkflowHandle(handleId);
  return (
    handle.isTypeKnown && handle.mode === "outputs" && handle.type === "main" && handle.index === 0
  );
}

function nodeView(
  node: WorkflowNode,
  step: WorkflowStep | undefined,
  firstOutputEdgeCount: number | undefined,
  nowMs: number,
  locale: string,
): RunGraphNodeView {
  const status = step?.status ?? "pending";
  const waitCause = status === "waiting" ? step?.waitCause : undefined;
  const resumeStamp = status === "waiting" ? step?.resumeAt : undefined;
  const resumeFigure = resumeStamp === undefined ? undefined : { at: resumeStamp, nowMs, locale };
  const stateWords =
    waitCause === undefined
      ? STEP_STATUS_WORDS[status]
      : `${STEP_STATUS_WORDS[status]} on ${WAIT_CAUSE_WORDS[waitCause]}`;
  const isDisabled = node.disabled === true;
  const attemptWords =
    step === undefined || step.attempt === 1
      ? undefined
      : ["Attempt ", { wire: formatCount(step.attempt) }];
  const outputCount = step === undefined ? undefined : ownOutputCount(step, firstOutputEdgeCount);
  const errorLine = status === "failed" ? failureLine(step) : undefined;
  return {
    node,
    status,
    waitCause,
    isWaitingOnPerson: isPersonWaitCause(waitCause),
    isDisabled,
    attemptWords,
    outputCount,
    errorLine,
    resumeFigure,
    stateWords,
    accessibleName: [
      node.name,
      isDisabled ? "Disabled" : undefined,
      stateWords,
      attemptWords === undefined ? undefined : joinFigureSentence(attemptWords),
      outputCount === undefined
        ? undefined
        : joinFigureSentence(itemCountWords(outputCount, "wire")),
      errorLine === undefined ? undefined : joinFigureSentence(errorLine),
      resumeFigure === undefined
        ? undefined
        : `${RUN_GRAPH_RESUME_WORDS} ${formatDayClock(resumeFigure.at, nowMs, locale)}`,
    ]
      .filter(isPresent)
      .join(" · "),
  };
}

/**
 * The count of a step that ran through: its first output's edge count where an edge leaves
 * that handle, else the count its output holds, inline or as an artifact.
 */
function ownOutputCount(
  step: WorkflowStep,
  firstOutputEdgeCount: number | undefined,
): number | undefined {
  if (!HAS_OWN_OUTPUT[step.status]) {
    return undefined;
  }
  if (firstOutputEdgeCount !== undefined) {
    return firstOutputEdgeCount;
  }
  return step.outputRef.kind === "inline" ? step.outputRef.items.length : step.outputRef.itemCount;
}

/**
 * The failing item, numbered from 0 as `$itemIndex` and the payload table number it, then the
 * error's first line.
 */
function failureLine(step: WorkflowStep | undefined): readonly FigureSentencePart[] | undefined {
  const itemIndex = step?.error?.itemIndex;
  const message = firstLine(step?.error?.message);
  const item: readonly FigureSentencePart[] =
    itemIndex === undefined ? [] : ["Item ", { wire: formatCount(itemIndex) }];
  if (message === undefined) {
    return item.length === 0 ? undefined : item;
  }
  return item.length === 0 ? [message] : [...item, ` · ${message}`];
}

function isPresent(part: string | undefined): part is string {
  return part !== undefined;
}

function firstLine(message: string | undefined): string | undefined {
  const line = message?.split("\n", 1)[0]?.trim();
  return line === undefined || line === "" ? undefined : line;
}
