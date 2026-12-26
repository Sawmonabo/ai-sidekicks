import "./RunActivity.css";
import "./questions.css";
import { ChainQuestion } from "./page/components/ChainQuestion.js";
import { StepForm } from "./page/step/components/StepForm.js";

import { useCallback, useMemo } from "react";
import type { WorkflowRunListResponse } from "@ai-sidekicks/contracts/workflow/run/list";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import type { WorkflowSessionProps, WorkflowRunScope } from "#renderer/registries/workflows.js";
import type { WorkflowMessage } from "#renderer/store/session/entities/vocabulary.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { WorkflowRefusal } from "#renderer/features/workflows/components/WorkflowRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { parseInstant } from "#renderer/lib/instant.js";
import {
  formatCount,
  formatRelativeTime,
  formatUnitDuration,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { workflowRunsRoute } from "#renderer/routing/readers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { RunStatusChip } from "../components/RunStatusChip.js";
import { ArtifactViewer } from "../components/ArtifactViewer/ArtifactViewer.js";
import { useWorkflowNoticeFeed } from "../hooks/useWorkflowNoticeFeed.js";
import { useRunTimesNow } from "../hooks/useRunTimesNow.js";
import { useRunList } from "./hooks/useRunList.js";
import { AttachmentChip } from "#renderer/components/AttachmentChip/AttachmentChip.js";
import { useRunDocument } from "./page/hooks/useRunDocument.js";
import { NO_RUN_FILTERS } from "./filters.js";
import { liveStepWords, rowDuration } from "./row.js";
import { OlderRuns } from "./components/OlderRuns.js";
import { currentStep } from "./steps.js";
import { runDurationWords } from "./duration.js";
import { isGoing } from "./controls.js";

/** A workflow's own history, or the one run a person or sidekick asked for in a conversation. */
export function RunActivity(props: WorkflowSessionProps): React.JSX.Element {
  if ("question" in props) return <WorkflowQuestion {...props.question} />;
  const { activity, frameStore } = props;
  const openRun = (id: string): void => frameStore.navigate(workflowRunsRoute(id));
  if (activity.kind === "history" || activity.kind === "inspector") {
    const key = activity.kind === "history" ? activity.sessionId : activity.workspaceId;
    return <SessionRuns key={key} activity={activity} onOpen={openRun} />;
  }
  const runId =
    activity.kind === "progress" ? activity.start.workflowRunId : activity.posted.workflowRunId;
  return (
    <article className="meridian-workflow-activity">
      <div className="meridian-workflow-activity__facts">
        <Glyph name="workflow" size={GLYPH_SIZE_ROW} />
        {activity.kind === "progress" ? (
          <RunProgress {...activity} />
        ) : (
          <>
            <strong>{activity.posted.name}</strong>
            <RunStatusChip status={activity.posted.status} />
            <WireFigure value={formatUnitDuration(activity.posted.durationMs)} />
          </>
        )}
        <button type="button" className="meridian-link-button" onClick={() => openRun(runId)}>
          Open run
        </button>
      </div>
      {activity.kind === "result" ? (
        <>
          {activity.posted.summary === undefined ? null : (
            <p className="meridian-workflow-activity__summary">{activity.posted.summary}</p>
          )}
          {activity.posted.files.map((file, index) => (
            <ArtifactViewer key={`${file.artifactId}:${index}`} file={file}>
              <AttachmentChip name={file.fileName} sizeBytes={file.size} />
            </ArtifactViewer>
          ))}
        </>
      ) : null}
    </article>
  );
}

function WorkflowQuestion(
  question: Extract<WorkflowSessionProps, { question: unknown }>["question"],
): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const runId = question.kind === "chain" ? question.workflowRunId : undefined;
  const load = useMemo(
    () =>
      runId === undefined
        ? undefined
        : (signal: AbortSignal) =>
            callDaemon(bridge, "workflow.run.read", { workflowRunId: runId }, { signal }),
    [bridge, runId],
  );
  const { reply, retry } = useDaemonRead(load);
  const chain = reply?.status === "served" ? reply.value : undefined;
  const nowMs = useRunTimesNow({
    drawn: [chain],
    isTicking: false,
    namesDays: chain?.chainQuestion?.state === "open" && chain.chainRoot !== undefined,
    isPartOfDayShown: false,
  });
  if (question.kind === "form")
    return <StepForm bridge={bridge} stepKey={question.step} onAnswered={question.onAnswered} />;
  if (reply === undefined)
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  if (reply.status === "refused")
    return (
      <Nothing
        placement="block"
        kind="error"
        title={refusedActWords("load run", reply.refusal)}
        action={<TryAgainButton onPress={retry} />}
        attempt={reply.refusal}
      />
    );
  const { chainQuestion, chainRoot } = reply.value;
  if (chainQuestion === undefined || chainRoot === undefined) return null;
  return (
    <ChainQuestion
      isSession
      question={chainQuestion}
      chainRoot={chainRoot}
      bridge={bridge}
      nowMs={nowMs}
      onAnswered={question.onAnswered}
    />
  );
}

// The session's stream moves the start row's sequence whenever its run advances. Only a drawn
// progress row reads the record, never a settled result.
function RunProgress({
  start,
  sequence,
}: Extract<WorkflowMessage, { kind: "progress" }>): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const load = useCallback(
    (signal: AbortSignal) =>
      callDaemon(bridge, "workflow.run.read", { workflowRunId: start.workflowRunId }, { signal }),
    [bridge, start.workflowRunId],
  );
  const { reply: read, retry } = useDaemonRead(load, sequence);
  const run = read?.status === "served" ? read.value : undefined;
  const document = useRunDocument(
    bridge,
    start.definitionId,
    run?.workflowVersionId ?? start.workflowVersionId,
  );
  const end = run?.finishedAt === undefined ? undefined : parseInstant(run.finishedAt);
  const isTicking =
    document.read.kind === "read" &&
    run !== undefined &&
    end?.kind !== "instant" &&
    isGoing(run.status) &&
    parseInstant(run.startedAt).kind === "instant";
  const nowMs = useRunTimesNow({
    drawn: [run, isTicking],
    isTicking,
    namesDays: false,
    isPartOfDayShown: false,
  });
  if (read?.status === "refused")
    return (
      <Nothing
        placement="block"
        kind="error"
        title={refusedActWords("load run", read.refusal)}
        action={<TryAgainButton onPress={retry} />}
        attempt={read.refusal}
      />
    );
  if (document.read.kind === "failed")
    return (
      <Nothing
        placement="block"
        kind="error"
        title={refusedActWords("load workflow", document.read.refusal)}
        action={<TryAgainButton onPress={document.readAgain} />}
        attempt={document.read.refusal}
      />
    );
  if (run === undefined || document.read.kind === "reading")
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  const time = end?.kind === "instant" ? end.epochMilliseconds : isTicking ? nowMs : undefined;
  return (
    <>
      <strong>{document.read.document.name}</strong>
      <RunStatusChip status={run.status} waitCause={currentStep(run)?.waitCause} />
      {run.liveStep === undefined ? null : <FigureSentence parts={liveStepWords(run.liveStep)} />}
      {time === undefined ? null : <WireFigure value={runDurationWords(run.startedAt, time)} />}
    </>
  );
}

function SessionRuns({
  activity,
  onOpen,
}: {
  readonly activity: WorkflowRunScope;
  readonly onOpen: (id: string) => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const locale = useClockLocale();
  const { feed, state: feedState } = useWorkflowNoticeFeed(
    bridge,
    clock,
    true,
    activity.kind === "history" ? activity.sessionId : undefined,
  );
  const sources = useMemo(() => ({ bridge, clock, feed }), [bridge, clock, feed]);
  const {
    listRead,
    listAsk,
    listState: state,
    loadEarlier,
  } = useRunList(
    sources,
    NO_RUN_FILTERS,
    activity.kind === "history"
      ? { sessionId: activity.sessionId }
      : { workspaceId: activity.workspaceId },
  );
  const compact = activity.kind === "inspector";
  const answer = state.kind === "loaded" ? state.value : undefined;
  const history = compact ? undefined : answer?.response.runs;
  const nowMs = useRunTimesNow({
    drawn: [history],
    isTicking: history?.some((run) => run.durationMs === undefined && isGoing(run.status)) ?? false,
    namesDays: history !== undefined && history.length > 0,
    isPartOfDayShown: false,
  });
  const refresh = (): void => {
    listRead.refresh("user-request");
  };
  if (state.kind === "failed")
    return (
      <Nothing
        kind="error"
        title={refusedActWords("load runs", state.refusal)}
        placement="block"
        action={<TryAgainButton onPress={refresh} />}
        attempt={state.refusal}
      />
    );
  if (answer === undefined)
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  const older = (
    <OlderRuns
      answer={answer}
      isLoading={answer.ask.pageCount < listAsk.pageCount}
      onLoadEarlier={loadEarlier}
      onRetry={refresh}
    />
  );
  if (compact) {
    return (
      <section aria-label="Runs here">
        <h3>
          Runs here
          {answer.response.totalCount > 0 ? " · " + formatCount(answer.response.totalCount) : null}
        </h3>
        {feedState.kind === "failed" ? (
          <WorkflowRefusal action="follow runs" refusal={feedState.refusal} />
        ) : null}
        <RunsHere response={answer.response} onOpen={onOpen} />
        {older}
      </section>
    );
  }
  return (
    <section className="meridian-workflow-history" aria-label="Workflow runs">
      {feedState.kind === "failed" ? (
        <WorkflowRefusal action="follow runs" refusal={feedState.refusal} />
      ) : null}
      {answer.response.runs.length === 0 ? (
        <Nothing kind="empty" title="No runs yet" placement="block" />
      ) : null}
      {answer.response.runs.map((run) => (
        <article key={run.workflowRunId} className="meridian-workflow-activity">
          <div className="meridian-workflow-activity__facts">
            <strong>{run.definitionName}</strong>
            <RunStatusChip status={run.status} waitCause={run.waitCause} />
            <DayClockFigure at={run.startedAt} nowMs={nowMs} locale={locale} />
            <FigureSentence parts={rowDuration(run, nowMs)} />
            <button
              type="button"
              className="meridian-link-button"
              onClick={() => onOpen(run.workflowRunId)}
            >
              Open run
            </button>
          </div>
          {run.liveStep === undefined ? null : (
            <FigureSentence parts={liveStepWords(run.liveStep)} />
          )}
        </article>
      ))}
      {older}
    </section>
  );
}

function RunsHere({
  response,
  onOpen,
}: {
  readonly response: WorkflowRunListResponse;
  readonly onOpen: (id: string) => void;
}): React.JSX.Element {
  const clock = useClock();
  const locale = useClockLocale();
  const now = useRelativeTimesNow(
    clock,
    response.runs.map((run) => run.startedAt),
  );
  if (response.runs.length === 0) return <span>No runs yet.</span>;
  return (
    <ul className="meridian-workflow-history__links">
      {response.runs.map((run) => (
        <li key={run.workflowRunId}>
          <button
            className="meridian-workflow-history__link"
            type="button"
            onClick={() => onOpen(run.workflowRunId)}
          >
            <HoverLabel text={run.definitionName} textRole="visible-text">
              <span>{run.definitionName}</span>
            </HoverLabel>
            {" · "}
            <WireFigure
              value={formatRelativeTime(run.startedAt, now, locale)}
              hoverLabel={formatZonedDateTime(run.startedAt, locale)}
            />
            {isGoing(run.status) ? " · running" : null}
          </button>
        </li>
      ))}
    </ul>
  );
}
