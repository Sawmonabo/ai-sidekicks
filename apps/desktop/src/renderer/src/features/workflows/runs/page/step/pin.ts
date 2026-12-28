// Artifact items are checked when read. A run's graph alone cannot tell whether they carry files.

import type {
  WorkflowItem,
  WorkflowPinnedItem,
} from "@ai-sidekicks/contracts/workflow/definition/item";
import type { WorkflowDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import { deriveWorkflowHandles } from "@ai-sidekicks/contracts/workflow/definition/check";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";

import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { readWorkflowPayloadItems } from "#renderer/services/artifacts/workflow-payload-items.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { kindOf } from "#renderer/features/workflows/canvas/kinds.js";
import type { RunControlAvailability } from "../../controls.js";
import { nodeExecution } from "../../steps.js";
import { findDocumentNode } from "../document-node.js";

const PIN_CARRIES_FILE_REFUSAL: Refusal = refuse(
  "workflows",
  "pin-carries-file",
  "Output that carries a file cannot be pinned as test data.",
);

/** Whether the configured kind in this version has a single main output. */
export function canPinNode(
  document: WorkflowDocument | undefined,
  nodeId: string,
  kinds: readonly WorkflowNodeKindSpec[] | undefined,
): boolean | undefined {
  if (document === undefined) return undefined;
  const node = findDocumentNode(document, nodeId);
  if (node === undefined) return false;
  if (kinds === undefined) return undefined;
  const kind = kindOf(kinds, node);
  return kind === undefined ? undefined : deriveWorkflowHandles(kind, node).canPin;
}

/** Both the output's source and the destination for the pin must allow a single main output. */
export function pinAvailability(
  document: WorkflowDocument | undefined,
  step: WorkflowStep,
  kinds: readonly WorkflowNodeKindSpec[] | undefined,
  target: WorkflowDocument | undefined,
): RunControlAvailability {
  if (step.outputRef.kind === "inline" && carriesFile(step.outputRef.items)) {
    return { kind: "hidden" };
  }
  const canPin = canPinNode(document, step.nodeId, kinds);
  const acceptsPin = target === document ? canPin : canPinNode(target, step.nodeId, kinds);
  if (canPin === false || acceptsPin === false) return { kind: "hidden" };
  if (step.outputItemCounts.length === 0) {
    return step.status === "pending" ||
      step.status === "running" ||
      step.status === "waiting" ||
      step.status === "waitingMemory"
      ? { kind: "refused", reason: "Wait for this step to finish" }
      : { kind: "hidden" };
  }
  if (canPin === undefined)
    return { kind: "refused", reason: "This step’s outputs are unavailable" };
  return acceptsPin === undefined
    ? { kind: "refused", reason: "The saved step’s outputs are unavailable" }
    : { kind: "allowed" };
}

/** Copying a run pins the trigger output from its active execution. */
export function copyPin(
  run: WorkflowRunReadResponse,
  document: WorkflowDocument | undefined,
  kinds: readonly WorkflowNodeKindSpec[] | undefined,
): { step: WorkflowStep | undefined; availability: RunControlAvailability } {
  if (document === undefined) {
    return {
      step: undefined,
      availability: { kind: "refused", reason: "The run’s workflow version is unavailable" },
    };
  }
  const { latest: step } = nodeExecution(run.steps, document.trigger.id, undefined, document);
  if (step === undefined) return { step, availability: { kind: "hidden" } };
  const availability = pinAvailability(document, step, kinds, document);
  return {
    step,
    availability:
      availability.kind === "refused"
        ? { kind: "refused", reason: "The trigger’s output is unavailable" }
        : availability,
  };
}

/** The items as a pin sends them, or `undefined` when any of them carries a file. */
export function pinnedItemsOf(items: readonly WorkflowItem[]): WorkflowPinnedItem[] | undefined {
  if (carriesFile(items)) {
    return undefined;
  }
  return items.map(({ binary: _binary, ...item }) => item);
}

/** Read the step's actual output, refusing a binary item even when it was kept as an artifact. */
export async function readPinnedItems(
  bridge: PlatformBridge,
  step: WorkflowStep,
  signal: AbortSignal,
): Promise<DaemonReply<WorkflowPinnedItem[]>> {
  const { outputRef } = step;
  const read =
    outputRef.kind === "inline"
      ? ({ status: "served", value: outputRef.items } as const)
      : await readWorkflowPayloadItems(bridge, outputRef.artifactId, signal);
  if (read.status === "refused") return read;
  const items = pinnedItemsOf(read.value);
  return items === undefined
    ? { status: "refused", refusal: PIN_CARRIES_FILE_REFUSAL }
    : { status: "served", value: items };
}

function carriesFile(items: readonly WorkflowItem[]): boolean {
  return items.some((item) => item.binary !== undefined && Object.keys(item.binary).length > 0);
}
