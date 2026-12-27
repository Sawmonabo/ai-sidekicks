// What the run graph shows about each node, read from the document and the run's steps: the
// state its ring carries, whether that ring is amber, whether the node is disabled, the item
// count of its first output, the failure line with its failing item, the words a screen reader
// hears and which edges a run is flowing through. Pure and free of the graph
// library, so the page's own chunk can read it without pulling the canvas in.

import type {
  WorkflowDocument,
  WorkflowNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { attachedToolIds } from "#renderer/features/workflows/canvas/nodes.js";
import { parseWorkflowHandle } from "@ai-sidekicks/contracts/workflow/definition/handle-parsing";
import type {
  WorkflowStepStatus,
  WorkflowWaitCause,
} from "@ai-sidekicks/contracts/workflow/run/status";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";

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
  /** An attached tool outside the main flow has no pending execution. */
  readonly status: WorkflowStepStatus | "attached";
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

/** An attached tool can be called by another step without running independently. */
export const ATTACHED_TOOL = "Attached tool";

/** The words a node's resume instant follows, on the box and in its accessible name. */
export const RUN_GRAPH_RESUME_WORDS = "Resumes at";

/** Each node shows its latest execution, even while the builder is editing its name. */
export function runNodeReader(
  document: WorkflowDocument,
  steps: readonly WorkflowStep[],
  nowMs: number,
  locale: string,
): (node: WorkflowNode) => RunGraphNodeView {
  const latest = latestStepByNode(steps);
  const attached = attachedToolIds(document.trigger.id, document.edges);
  return (node) => nodeView(node, latest.get(node.id), attached.has(node.id), nowMs, locale);
}

/**
 * Follow only the main output recorded for each running step's input slot. Two branches between
 * the same nodes, or a tool also used as a regular step, need distinct paths.
 */
export function flowingEdgeIds(
  document: WorkflowDocument,
  steps: readonly WorkflowStep[],
): ReadonlySet<string> {
  const latest = latestStepByNode(steps);
  const flowing = new Set<string>();
  for (const edge of document.edges) {
    const step = latest.get(edge.target);
    if (step?.status !== "running") continue;
    const input = parseWorkflowHandle(edge.targetHandle);
    const output = parseWorkflowHandle(edge.sourceHandle);
    if (input.type !== "main" || output.type !== "main") continue;
    const source = step.source[input.index];
    if (source?.nodeId === edge.source && source.outputIndex === output.index) flowing.add(edge.id);
  }
  return flowing;
}

/** The latest pass for each node shown on the graph, including reused steps. */
export function latestStepByNode(steps: readonly WorkflowStep[]): Map<string, WorkflowStep> {
  const latest = new Map<string, WorkflowStep>();
  for (const step of steps) {
    if (step.isActive && isLaterStep(step, latest.get(step.nodeId))) {
      latest.set(step.nodeId, step);
    }
  }
  return latest;
}

function nodeView(
  node: WorkflowNode,
  step: WorkflowStep | undefined,
  attached: boolean,
  nowMs: number,
  locale: string,
): RunGraphNodeView {
  const status = step?.status ?? (attached ? "attached" : "pending");
  const waitCause = status === "waiting" ? step?.waitCause : undefined;
  const resumeStamp = status === "waiting" ? step?.resumeAt : undefined;
  const resumeFigure = resumeStamp === undefined ? undefined : { at: resumeStamp, nowMs, locale };
  const stateWords =
    status === "attached"
      ? ATTACHED_TOOL
      : waitCause === undefined
        ? STEP_STATUS_WORDS[status]
        : `${STEP_STATUS_WORDS[status]} on ${WAIT_CAUSE_WORDS[waitCause]}`;
  const isDisabled = node.disabled === true;
  const attemptWords =
    step === undefined || step.attempt === 1
      ? undefined
      : ["Attempt ", { wire: formatCount(step.attempt) }];
  const outputCount = step?.outputItemCounts[0];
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
