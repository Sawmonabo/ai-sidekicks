import { Popover } from "@base-ui/react/popover";
import { useState } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import { useWorkflowQuery } from "../../hooks/useWorkflowQuery.js";
import type { Inspection } from "./context.js";

/** Values kept for the entire workflow are cleared together, across all its versions. */
export function KeptValues({
  inspection,
  definitionId,
}: {
  readonly inspection: Inspection;
  readonly definitionId: WorkflowDefinitionId;
}): React.JSX.Element {
  const { location, run } = inspection;
  const { bridge, clock } = location.sources;
  const locale = useClockLocale();
  const [confirming, confirm] = useState(false);
  const list = useWorkflowQuery(
    bridge,
    JSON.stringify([definitionId, run?.workflowRunId, run?.status, run?.steps.length]),
    async (signal) =>
      unwrapDaemonReply(
        await callDaemon(bridge, "workflow.keptValue.list", { definitionId }, { signal }),
      ),
    { shouldRetryFailedReads: true },
  );
  const clear = useWorkflowCall(
    () => callDaemon(bridge, "workflow.keptValue.clear", { definitionId }),
    () => {
      confirm(false);
      list.retry();
    },
  );
  const { state } = list;
  if (state.kind === "not-loaded")
    return <LoadingNotice title="Loading kept values…" clock={clock} />;
  if (state.kind === "failed")
    return (
      <CatalogFailure
        words={refusedActWords("load kept values", state.refusal)}
        attempt={state.refusal}
        retry={state.retryStanding === "spent" ? list.retry : undefined}
      />
    );
  const { values } = state.value;
  return (
    <fieldset>
      <legend>Kept values</legend>
      {values.length === 0 ? (
        <small>No values kept.</small>
      ) : (
        <>
          <dl>
            {values.map((row) => (
              <div key={row.name}>
                <dt>{row.name}</dt>
                <dd>
                  <pre>{JSON.stringify(row.value, null, 2)}</pre>
                  <ActionButton
                    onClick={() => {
                      location.openRun(row.keptByRunId);
                    }}
                  >
                    Run · {formatZonedDateTime(row.keptAt, locale)}
                  </ActionButton>
                </dd>
              </div>
            ))}
          </dl>
          <WorkflowPopover
            label="Clear kept values"
            title="Clear these values for every version?"
            open={confirming}
            onOpenChange={(open) => {
              if (clear.state.kind === "sending") return;
              if (!open) clear.reset();
              confirm(open);
            }}
          >
            <p>{values.map((row) => row.name).join(", ")}</p>
            {clear.state.kind === "refused" && (
              <small className="meridian-workflow-field-failure">
                <AnnouncedLine
                  element="span"
                  words={refusedActWords("clear kept values", clear.state.refusal)}
                  politeness="assertive"
                  attempt={clear.state.refusal}
                />
              </small>
            )}
            <div className="meridian-workflow-line">
              <Popover.Close disabled={clear.state.kind === "sending"}>Cancel</Popover.Close>
              <ActionButton
                disabled={clear.state.kind === "sending"}
                onClick={() => {
                  clear.take(undefined);
                }}
              >
                Clear kept values
              </ActionButton>
            </div>
          </WorkflowPopover>
        </>
      )}
    </fieldset>
  );
}
