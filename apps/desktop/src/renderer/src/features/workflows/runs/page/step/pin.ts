// Artifact items are checked when read. A run's graph alone cannot tell whether they carry files.

import type {
  WorkflowItem,
  WorkflowPinnedItem,
} from "@ai-sidekicks/contracts/workflow/definition/item";
import type { WorkflowDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import { deriveWorkflowHandles } from "@ai-sidekicks/contracts/workflow/definition/check";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";

import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { readWorkflowPayloadItems } from "#renderer/services/artifacts/workflow-payload-items.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { kindOf } from "#renderer/features/workflows/canvas/kinds.js";
import type { RunControlAvailability } from "../../controls.js";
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
  const node = findDocumentNode(document, nodeId);
  if (node === undefined || kinds === undefined) return undefined;
  const kind = kindOf(kinds, node);
  return kind === undefined ? undefined : deriveWorkflowHandles(kind, node).canPin;
}

/** Whether `Pin this output` may act on this step of a run pinned to `document`. */
export function pinAvailability(
  document: WorkflowDocument | undefined,
  step: WorkflowStep,
  kinds: readonly WorkflowNodeKindSpec[] | undefined,
): RunControlAvailability {
  const canPin = canPinNode(document, step.nodeId, kinds);
  if (canPin === undefined) {
    return { kind: "refused", reason: "This step’s outputs are unavailable" };
  }
  if (!canPin) {
    return { kind: "refused", reason: "Only a step with one main output can be pinned" };
  }
  if (step.outputRef.kind === "inline" && pinnedItemsOf(step.outputRef.items) === undefined) {
    return { kind: "refused", reason: PIN_CARRIES_FILE_REFUSAL.detail };
  }
  return { kind: "allowed" };
}

/** The items as a pin sends them, or `undefined` when any of them carries a file. */
export function pinnedItemsOf(items: readonly WorkflowItem[]): WorkflowPinnedItem[] | undefined {
  if (items.some((item) => item.binary !== undefined && Object.keys(item.binary).length > 0)) {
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
