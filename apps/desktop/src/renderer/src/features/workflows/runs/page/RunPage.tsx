// The run header stays in view while the reader moves between the graph and a step's artifacts.

import "./RunPage.css";

import { AnswerAccess } from "#renderer/services/daemon/answers/reading.js";
import { useContext, useLayoutEffect, useRef } from "react";

import type { WorkflowVersionsHandoff } from "../../handoffs.js";
import type { SessionPointerControl, SessionPointerOutcome } from "../../open-session.js";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { ScreenBack } from "#renderer/components/ScreenBack/ScreenBack.js";
import { RunReadFailure } from "../../components/RunReadFailure.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { isTextEntryTarget, isUnclaimedEscape } from "#renderer/lib/editable-target.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useRunTimesNow } from "../../hooks/useRunTimesNow.js";
import type { WorkflowRunComparison } from "../comparison.js";
import type { WorkflowReadSources } from "../../reading.js";
import { ChainQuestion } from "./components/ChainQuestion.js";
import { GRAPH_TAB, useRunArtifacts } from "./hooks/useRunArtifacts.js";
import { RunArtifactTabs } from "./components/RunArtifactTabs.js";
import { RunHeader } from "./components/RunHeader.js";
import type { ReviewOpener } from "./components/OpenInReview.js";
import { StepPanel } from "./step/components/StepPanel.js";
import { useRunPage } from "./hooks/useRunPage.js";
import { findDocumentNode } from "./document-node.js";
import { useKindList } from "../../hooks/useKindList.js";
import { RunGraph } from "./graph/RunGraph.js";
import { UnloadedRunGraph } from "./graph/UnloadedRunGraph.js";
import { GoneSessionStepBackContext } from "../../gone-session-step-back.js";
import type { PayerReading } from "#renderer/lib/provider-accounts/listing.js";

/** What one run's page is drawn from, and where its links lead. */
export interface RunPageProps {
  readonly isFolded?: boolean;
  readonly sources: WorkflowReadSources;
  readonly workflowRunId: string;
  /** The complete live library, undefined until the read succeeds. */
  readonly definitions: readonly WorkflowDefinitionSummary[] | undefined;
  readonly payerOf: (providerAccountId: string) => PayerReading;
  readonly onShowVersion: (handoff: WorkflowVersionsHandoff) => void;
  readonly onCopyRun: (run: WorkflowRunReadResponse) => void;
  readonly onOpenRun: (workflowRunId: string) => void;
  /** Open a session, unless the background service answers it no longer exists. */
  readonly onOpenSession: (
    sessionId: string,
    pressedControl: SessionPointerControl,
  ) => Promise<SessionPointerOutcome>;
  /** Open a session with the message a cursor names in view, or at its foot without one. */
  readonly onOpenMessage: (
    sessionId: string,
    messageAnchorCursor: EventCursor | undefined,
    pressedControl: SessionPointerControl,
  ) => Promise<SessionPointerOutcome>;
  /** Open this workflow in the builder. */
  readonly onOpenWorkflow: (definitionId: string) => void;
  /**
   * Open Review on what a run changed between two of its snapshots, in the run's session, unless
   * the session no longer exists.
   */
  readonly onOpenReview: (
    comparison: WorkflowRunComparison,
    pressedControl: SessionPointerControl,
  ) => Promise<SessionPointerOutcome>;
  /** The daemon has no run by this id. */
  readonly onRunMissing: () => void;
  /** Leave the run's page for the runs list. */
  readonly onBackToList: () => void;
  /** A person answered one of this run's waits. */
  readonly onAnswered: () => void;
}

/**
 * A run's page. While it is being read it reads `Loading…`; a read that fails reads
 * `Couldn't load run` and offers `Try again` after retries. Outside a text field Escape
 * closes the active artifact, then the step panel, then returns to the runs list.
 */
export function RunPage(props: RunPageProps): React.JSX.Element {
  const artifacts = useRunArtifacts(props.sources.bridge);
  const page = useRunPage({
    onShowGraph: () => artifacts.select(GRAPH_TAB),
    sources: props.sources,
    workflowRunId: props.workflowRunId,
    onRunMissing: props.onRunMissing,
    onAnswered: props.onAnswered,
  });
  const clock = useClock();
  const catalog = useKindList(props.sources.bridge);
  const pageRef = useRef<HTMLDivElement>(null);
  const { runState } = page;
  // Once the page draws what its read answered, a step back's line takes its place: on the control
  // that claimed it in this same commit, else at the top. A missing run leaves for the list.
  const settleGoneSessionLine = useContext(GoneSessionStepBackContext)?.settle;
  const isAnswerDrawn = runState.kind !== "not-loaded" && !page.isRunMissing;
  useLayoutEffect(() => {
    if (isAnswerDrawn) {
      settleGoneSessionLine?.();
    }
  }, [isAnswerDrawn, settleGoneSessionLine]);
  // The day the graph, the step panel and the chain question count their instants from: it moves
  // at midnight, never each second, so a going run's ticking stays in its header.
  const dayNowMs = useRunTimesNow({
    drawn: [runState],
    isTicking: false,
    namesDays: runState.kind === "loaded",
    isPartOfDayShown: false,
  });
  if (runState.kind === "not-loaded" || page.isRunMissing) {
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  }
  if (runState.kind === "failed") {
    return <RunReadFailure state={runState} retry={page.readRunAgain} />;
  }
  const run = runState.value;
  const documentRead = page.document.read;
  const document = documentRead.kind === "read" ? documentRead.document : undefined;
  const nodeKind = (nodeId: string): string | undefined => findDocumentNode(document, nodeId)?.kind;
  const nodeName = (nodeId: string): string =>
    findDocumentNode(document, nodeId)?.name ?? "This step";
  const openReview: ReviewOpener = (from, to, pressedControl) =>
    props.onOpenReview(
      { sessionId: run.sessionId, workflowRunId: run.workflowRunId, from, to },
      pressedControl,
    );
  const definition = props.definitions?.find((entry) => entry.id === run.definitionId);
  const name = workflowNameOf(run, definition?.name, document);
  const showStep =
    props.isFolded && page.selectedNodeId !== undefined && artifacts.selected === GRAPH_TAB;
  const backToRun = (): void => {
    page.selectNode(undefined);
    pageRef.current?.focus({ preventScroll: true });
  };
  const onKeyDown = (event: React.KeyboardEvent): void => {
    if (!isUnclaimedEscape(event) || isTextEntryTarget(event.target)) {
      return;
    }
    event.preventDefault();
    if (artifacts.selected !== GRAPH_TAB) {
      artifacts.close();
      return;
    }
    if (page.selectedNodeId === undefined) {
      props.onBackToList();
      return;
    }
    backToRun();
  };
  return (
    <AnswerAccess value={page.access}>
      <div
        className="meridian-workflow-run"
        data-workflow-step-level={showStep || undefined}
        ref={pageRef}
        tabIndex={-1}
        onKeyDown={onKeyDown}
      >
        {showStep && (
          <ScreenBack
            label={name ?? "Run"}
            accessibleName={`Back to ${name ?? "run"}`}
            onBack={backToRun}
          />
        )}
        <RunHeader
          run={run}
          workflowName={name}
          onShowVersion={props.onShowVersion}
          versionNumber={documentRead.kind === "read" ? documentRead.versionNumber : undefined}
          nodeKind={nodeKind}
          nodeName={nodeName}
          payerOf={props.payerOf}
          bridge={props.sources.bridge}
          onOpenRun={props.onOpenRun}
          onOpenSession={props.onOpenSession}
          onOpenMessage={props.onOpenMessage}
          onOpenWorkflow={props.onOpenWorkflow}
          onOpenReview={openReview}
        />
        {run.chainQuestion === undefined || run.chainRoot === undefined ? null : (
          <ChainQuestion
            isMainAnswer={!page.hasLocalQuestion}
            question={run.chainQuestion}
            chainRoot={run.chainRoot}
            bridge={props.sources.bridge}
            nowMs={dayNowMs}
            onAnswered={props.onAnswered}
          />
        )}
        <RunArtifactTabs bridge={props.sources.bridge} artifacts={artifacts}>
          <div className="meridian-workflow-run__body">
            <div className="meridian-workflow-run__graph" inert={showStep}>
              {documentRead.kind === "reading" ? (
                <UnloadedRunGraph state="loading" />
              ) : documentRead.kind === "failed" ? (
                <UnloadedRunGraph
                  state="failed"
                  onRetry={page.document.readAgain}
                  attempt={documentRead.refusal}
                />
              ) : catalog.state.kind === "failed" ? (
                <UnloadedRunGraph
                  state="failed"
                  onRetry={catalog.retry}
                  attempt={catalog.state.refusal}
                />
              ) : catalog.state.kind === "not-loaded" ? (
                <UnloadedRunGraph state="loading" />
              ) : (
                <RunGraph
                  document={documentRead.document}
                  kinds={catalog.state.value.kinds}
                  run={run}
                  selectedNodeId={page.selectedNodeId}
                  nowMs={dayNowMs}
                  onSelectNode={page.selectNode}
                />
              )}
            </div>
            {page.selectedNodeId === undefined ? null : (
              <StepPanel
                run={run}
                latestVersionId={
                  props.definitions === undefined
                    ? undefined
                    : (definition?.latestWorkflowVersionId ?? null)
                }
                onOpenArtifact={artifacts.open}
                documents={documentRead.kind === "read" ? documentRead : undefined}
                kinds={catalog.state.kind === "loaded" ? catalog.state.value.kinds : undefined}
                nodeId={page.selectedNodeId}
                selectedExecution={page.selectedExecution}
                onSelectExecution={(index) => page.selectNode(page.selectedNodeId, index)}
                nodeName={nodeName}
                payerOf={props.payerOf}
                bridge={props.sources.bridge}
                nowMs={dayNowMs}
                answers={page.answers}
                onAnswered={page.holdAnswered}
                onCopyRun={props.onCopyRun}
                onOpenRun={props.onOpenRun}
                onOpenReview={openReview}
                onOpenSession={props.onOpenSession}
                onClose={backToRun}
              />
            )}
          </div>
        </RunArtifactTabs>
      </div>
    </AnswerAccess>
  );
}

/**
 * The workflow's current name where the saved workflows list it, else the name saved in the
 * version the run pinned, else the chain's first run where that is this workflow; nothing until
 * one of them has been read.
 */
function workflowNameOf(
  run: WorkflowRunReadResponse,
  currentName: string | undefined,
  document: WorkflowDocument | undefined,
): string | undefined {
  if (currentName !== undefined) {
    return currentName;
  }
  if (document !== undefined) {
    return document.name;
  }
  return run.chainRoot?.definitionId === run.definitionId ? run.chainRoot.workflowName : undefined;
}
