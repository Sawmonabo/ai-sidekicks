import { Popover } from "@base-ui/react/popover";
import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import type { WorkflowKeptValueListResponse } from "@ai-sidekicks/contracts/workflow/kept-values";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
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
}): React.JSX.Element | null {
  const { location, run } = inspection;
  const { bridge, clock } = location.sources;
  const locale = useClockLocale();
  const { value: confirming, publish: confirm } = useSubjectScopedState<
    WorkflowKeptValueListResponse["values"] | undefined
  >(bridge, definitionId, () => undefined);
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
      confirm(undefined);
      list.retry();
    },
  );
  const { state } = list;
  // The line can move from the popup to the inspector on Cancel. Its attempt
  // belongs to this read and must survive that move.
  const refusal = state.kind === "failed" ? state.refusal : undefined;
  const words = refusal && refusedActWords("load kept values", refusal);
  useAnnounceWhenChanged(words, "assertive", { attempt: refusal });
  const notice =
    state.kind === "not-loaded" ? (
      <LoadingNotice title="Loading kept values…" clock={clock} />
    ) : state.kind === "failed" && words !== undefined ? (
      <InlineRefusal
        isQuiet
        isStanding
        code={state.refusal.code}
        detail={words}
        onTryAgain={state.retryStanding === "spent" ? list.retry : undefined}
      />
    ) : null;
  const current = state.kind === "loaded" ? state.value.values : undefined;
  const values = confirming ?? current;
  if (values === undefined) return notice;
  const changed = current !== undefined && !deepEqual(current, values);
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
            open={confirming !== undefined}
            onOpenChange={(open) => {
              if (clear.state.kind === "sending") return;
              if (!open) clear.reset();
              confirm(open ? current : undefined);
            }}
          >
            <p>{values.map((row) => row.name).join(", ")}</p>
            {notice}
            {changed && (
              <AnnouncedLine
                element="p"
                politeness="assertive"
                words="Kept values changed · Cancel to review them"
              />
            )}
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
                disabled={clear.state.kind === "sending" || current === undefined || changed}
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
