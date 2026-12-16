import { refusedActWords } from "#renderer/lib/code-words.js";
import { useState } from "react";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import { useWorkflowQuery } from "../../hooks/useWorkflowQuery.js";
import type { BuilderLocation } from "../author.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";
import { withLayout } from "../document.js";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";

/** Compare a saved version with the current one or restore its body as a fresh edit. */
export function Versions(props: {
  readonly saved: WorkflowDefinitionReadResponse;
  readonly location: BuilderLocation;
  readonly editing: WorkflowEditing;
  readonly kinds: WorkflowNodeKindSpec[];
  readonly initialVersion?: number | undefined;
  readonly close: () => void;
}): React.JSX.Element {
  const { saved, location } = props;
  const { bridge, clock } = location.sources;
  const locale = useClockLocale();
  const [selected, setSelected] = useState(props.initialVersion ?? saved.versionNumber);
  const list = useWorkflowQuery(bridge, saved.workflowVersionId, async (signal) =>
    unwrapDaemonReply(
      await callDaemon(
        bridge,
        "workflow.version.list",
        { workflowVersionId: saved.workflowVersionId },
        { signal },
      ),
    ),
  );
  const versions = list.state.kind === "loaded" ? list.state.value.versions : [];
  const active = versions.find((version) => version.versionNumber === selected);
  const compare = active?.workflowVersionId;
  const diff = useWorkflowQuery(
    bridge,
    compare === undefined || compare === saved.workflowVersionId
      ? undefined
      : `${compare}/${saved.workflowVersionId}`,
    async (signal) => {
      if (compare === undefined) throw new Error("Choose a version first.");
      return unwrapDaemonReply(
        await callDaemon(
          bridge,
          "workflow.version.diff.read",
          { fromWorkflowVersionId: compare, toWorkflowVersionId: saved.workflowVersionId },
          { signal },
        ),
      );
    },
  );
  const load = useWorkflowCall(
    (versionNumber: number) =>
      callDaemon(bridge, "workflow.version.read", { definitionId: saved.id, versionNumber }),
    (version) => {
      props.editing.restore(withLayout(version.document, props.kinds), version.versionNumber);
      props.close();
    },
  );
  if (list.state.kind === "not-loaded")
    return <LoadingNotice title="Loading versions…" clock={clock} />;
  if (list.state.kind === "failed")
    return (
      <div role="alert">
        {refusedActWords("load versions", list.state.refusal)}
        <TryAgainButton onPress={list.retry} />
      </div>
    );
  return (
    <>
      {versions.map((version) => {
        const counts = version.changesFromPrevious;
        return (
          <ActionButton
            key={version.workflowVersionId}
            aria-pressed={version === active}
            onClick={() => {
              setSelected(version.versionNumber);
            }}
          >
            v{version.versionNumber} · {formatZonedDateTime(version.createdAt, locale)} ·{" "}
            {version.savedBy.kind === "user" ? "You" : "Sidekick"}
            {counts !== undefined && (
              <small>
                {counts.nodesAdded} added · {counts.nodesChanged} changed · {counts.nodesRemoved}{" "}
                removed
              </small>
            )}
          </ActionButton>
        );
      })}
      {diff.state.kind === "failed" && (
        <div role="alert">
          {refusedActWords("compare versions", diff.state.refusal)}{" "}
          <TryAgainButton onPress={diff.retry} />
        </div>
      )}
      {diff.state.kind === "loaded" && (
        <section>
          <h4>Changes since version {selected}</h4>
          {diff.state.value.nodesAdded.map((node) => (
            <div key={node.id}>Added {node.name}</div>
          ))}
          {diff.state.value.nodesRemoved.map((node) => (
            <div key={node.id}>Removed {node.name}</div>
          ))}
          {diff.state.value.nodesChanged.map(({ before, after }) => (
            <details key={before.id}>
              <summary>Changed {after.name}</summary>
              <pre>{JSON.stringify({ before, after }, null, 2)}</pre>
            </details>
          ))}
          <small>
            {diff.state.value.edgesAdded.length} connections added ·{" "}
            {diff.state.value.edgesRemoved.length} removed
          </small>
        </section>
      )}
      {active !== undefined && (
        <div className="meridian-workflow-line">
          <ActionButton
            onClick={() => {
              location.showRuns({
                definitionId: saved.id,
                versionId: active.workflowVersionId,
                versionNumber: selected,
              });
            }}
          >
            Show runs
          </ActionButton>
          <ActionButton
            disabled={load.state.kind === "sending" || active.versionNumber === saved.versionNumber}
            onClick={() => {
              load.take(selected);
            }}
          >
            Restore version
          </ActionButton>
        </div>
      )}
      {load.state.kind === "refused" && (
        <div role="alert">{refusedActWords("open this version", load.state.refusal)}</div>
      )}
    </>
  );
}
