import { formatCount } from "#renderer/lib/wire/figures.js";
import { useLayoutEffect, useMemo, useState } from "react";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { WorkflowVersionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type {
  WorkflowVersionListEntry,
  WorkflowVersionListResponse,
} from "@ai-sidekicks/contracts/workflow/definition/versions";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorkflowQuery, type WorkflowQuery } from "../../hooks/useWorkflowQuery.js";
import type { BuilderLocation } from "../author.js";
import { drawComparison, type VersionDrawing } from "./comparison.js";

/** The read-only canvas selects nodes independently of the draft. */
export interface VersionComparison extends VersionDrawing {
  readonly selected: string;
  readonly select: (id: string) => void;
}

/** Reads and selection for one open history panel. */
export interface VersionPanel {
  readonly open: boolean;
  readonly show: () => void;
  readonly close: () => void;
  readonly list: WorkflowQuery<WorkflowVersionListResponse>;
  readonly versions: readonly WorkflowVersionListEntry[];
  readonly active: WorkflowVersionListEntry | undefined;
  readonly choose: (id: WorkflowVersionId) => void;
  readonly diff: WorkflowQuery<VersionDrawing>;
  readonly comparison: VersionComparison | undefined;
  readonly caption: string | undefined;
}

/** The panel and a save whose reply was lost both need the latest version and its author. */
export function useVersionList(
  bridge: PlatformBridge,
  workflowVersionId: WorkflowVersionId | undefined,
): WorkflowQuery<WorkflowVersionListResponse> {
  return useWorkflowQuery(
    bridge,
    workflowVersionId,
    async (signal) => {
      if (workflowVersionId === undefined) throw new Error("Save the workflow first.");
      return unwrapDaemonReply(
        await callDaemon(bridge, "workflow.version.list", { workflowVersionId }, { signal }),
      );
    },
    { shouldRetryFailedReads: true },
  );
}

/** Follow the daemon's version chain. A run's handoff selects its exact pinned version. */
export function useVersions(
  location: BuilderLocation,
  saved: WorkflowDefinitionReadResponse | undefined,
  kinds: WorkflowNodeKindSpec[],
): VersionPanel {
  const { bridge } = location.sources;
  const [open, setOpen] = useState(location.version !== undefined);
  const [chosen, setChosen] = useState(location.version?.versionId);
  const [node, setNode] = useState<string>();
  const historyKey = open ? saved?.workflowVersionId : undefined;
  const list = useVersionList(bridge, historyKey);
  const history = useLastVersionRead(bridge, historyKey, list);
  const versions = useMemo(() => history?.versions.toReversed() ?? [], [history]);
  const current = versions[0];
  const active =
    chosen === undefined ? current : versions.find((row) => row.workflowVersionId === chosen);
  const comparisonKey =
    active === undefined || current === undefined || active === current
      ? undefined
      : `${active.workflowVersionId}/${current.workflowVersionId}`;
  const diff = useWorkflowQuery(
    bridge,
    comparisonKey,
    async (signal) => {
      if (active === undefined || current === undefined || saved === undefined)
        throw new Error("Choose a version first.");
      const read = async (versionNumber: number) =>
        unwrapDaemonReply(
          await callDaemon(
            bridge,
            "workflow.version.read",
            { definitionId: saved.id, versionNumber },
            { signal },
          ),
        );
      const [source, latest, changes] = await Promise.all([
        read(active.versionNumber),
        current.workflowVersionId === saved.workflowVersionId ? saved : read(current.versionNumber),
        callDaemon(
          bridge,
          "workflow.version.diff.read",
          {
            fromWorkflowVersionId: active.workflowVersionId,
            toWorkflowVersionId: current.workflowVersionId,
          },
          { signal },
        ),
      ]);
      return drawComparison(source, latest, unwrapDaemonReply(changes), kinds);
    },
    { shouldRetryFailedReads: true },
  );
  const drawing = useLastVersionRead(bridge, comparisonKey, diff);
  return {
    open,
    show: () => setOpen(true),
    close: () => {
      setOpen(false);
      setChosen(undefined);
      setNode(undefined);
    },
    list,
    versions,
    active,
    choose: (id) => {
      setChosen(id);
      setNode(undefined);
    },
    diff,
    comparison:
      drawing === undefined
        ? undefined
        : {
            ...drawing,
            selected: node !== undefined && drawing.pairs.has(node) ? node : drawing.first,
            select: setNode,
          },
    caption:
      drawing === undefined
        ? undefined
        : `v${formatCount(drawing.source.versionNumber)} → v${formatCount(drawing.current)}`,
  };
}

// Keep the same canvas and Restore question on a refused refresh. Only fresh
// answers to both queries can authorize an action.
function useLastVersionRead<T>(
  bridge: PlatformBridge,
  key: string | undefined,
  { state }: WorkflowQuery<T>,
): T | undefined {
  const { value, publish } = useSubjectScopedState<T | undefined>(bridge, key, () => undefined);
  useLayoutEffect(() => {
    if (state.kind === "loaded") publish(state.value);
  }, [state, publish]);
  return state.kind === "loaded" ? state.value : value;
}
