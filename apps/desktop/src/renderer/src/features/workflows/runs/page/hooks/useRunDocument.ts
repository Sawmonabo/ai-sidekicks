import { useMemo, useState } from "react";

import type {
  WorkflowDefinitionId,
  WorkflowDocument,
  WorkflowVersionId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";

import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { stepDataVersionId } from "../../steps.js";
import { recordedReadFailure } from "../read-failure.js";

/** Where the run's pinned version stands: being read, read, or refused. */
export type RunDocumentRead =
  | { readonly kind: "reading" }
  | {
      readonly kind: "read";
      readonly versionNumber: number;
      readonly document: WorkflowDocument;
      readonly versions: ReadonlyMap<WorkflowVersionId, WorkflowDocument>;
      readonly versionNumbers: ReadonlyMap<WorkflowVersionId, number>;
    }
  | { readonly kind: "failed"; readonly refusal: Refusal };

/** The pinned version's read, and the press that asks for it again. */
export interface RunDocumentHold {
  readonly read: RunDocumentRead;
  readonly readAgain: () => void;
}

/**
 * Read the pinned version even after its workflow is deleted. Where a caller passes steps,
 * resolve the versions that supplied their outputs from the same version list.
 */
export function useRunDocument(
  bridge: PlatformBridge,
  definitionId: WorkflowDefinitionId | undefined,
  workflowVersionId: WorkflowVersionId | undefined,
  steps?: readonly WorkflowStep[],
  saved?: WorkflowDefinitionReadResponse,
): RunDocumentHold {
  const ids = useMemo(() => {
    const versions = new Set<WorkflowVersionId>();
    if (workflowVersionId === undefined) return versions;
    versions.add(workflowVersionId);
    for (const step of steps ?? []) versions.add(stepDataVersionId(step));
    return versions;
  }, [workflowVersionId, steps]);
  const [readRevision, setReadRevision] = useState(0);
  const { value: read } = useSubjectRead<RunDocumentRead, RunDocumentRead>(
    bridge,
    ids.size === 0 ? undefined : JSON.stringify([...ids]),
    (_subject, signal) =>
      workflowVersionId === undefined || definitionId === undefined
        ? undefined
        : readPinnedVersions(bridge, definitionId, workflowVersionId, ids, signal, saved),
    { unsettled: () => ({ kind: "reading" }), settled: (value) => value },
    readRevision,
  );
  return {
    read,
    readAgain: () => {
      setReadRevision((revision) => revision + 1);
    },
  };
}

async function readPinnedVersions(
  bridge: PlatformBridge,
  definitionId: WorkflowDefinitionId,
  workflowVersionId: WorkflowVersionId,
  ids: ReadonlySet<WorkflowVersionId>,
  signal: AbortSignal,
  saved: WorkflowDefinitionReadResponse | undefined,
): Promise<RunDocumentRead> {
  const versions = new Map<WorkflowVersionId, WorkflowDocument>();
  if (saved !== undefined && ids.has(saved.workflowVersionId)) {
    versions.set(saved.workflowVersionId, saved.document);
    if (ids.size === 1)
      return {
        kind: "read",
        versions,
        versionNumbers: new Map([[saved.workflowVersionId, saved.versionNumber]]),
        document: saved.document,
        versionNumber: saved.versionNumber,
      };
  }
  const chain = await callDaemon(
    bridge,
    "workflow.version.list",
    { workflowVersionId },
    { signal },
  );
  if (chain.status === "refused") {
    return recordedReadFailure(chain.refusal);
  }
  const numbers = new Map<WorkflowVersionId, number>();
  for (const entry of chain.value.versions) {
    if (ids.has(entry.workflowVersionId)) {
      numbers.set(entry.workflowVersionId, entry.versionNumber);
    }
  }
  for (const id of ids) {
    const versionNumber = numbers.get(id);
    if (versionNumber === undefined) {
      return recordedReadFailure(
        refuse(
          "workflows",
          "version-not-in-chain",
          "The version this run pinned is not in its workflow's version history.",
        ),
      );
    }
    if (versions.has(id)) continue;
    const version = await callDaemon(
      bridge,
      "workflow.version.read",
      { definitionId, versionNumber },
      { signal },
    );
    if (version.status === "refused") return recordedReadFailure(version.refusal);
    versions.set(id, version.value.document);
  }
  return {
    kind: "read",
    versions,
    versionNumbers: numbers,
    document: versions.get(workflowVersionId)!,
    versionNumber: numbers.get(workflowVersionId)!,
  };
}
