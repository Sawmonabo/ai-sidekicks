import {
  Activity,
  lazy,
  Suspense,
  useCallback,
  useContext,
  useState,
  useSyncExternalStore,
} from "react";
import { Menu } from "@base-ui/react/menu";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { RouteLink } from "#renderer/components/RouteLink/RouteLink.js";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";
import { SessionDestinationsContext } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { RunStartsContext, useRunStarts } from "./hooks/useRunStarts.js";
import { readConflictingWorkflowRun } from "#renderer/services/daemon/wire/identifiers.js";
import { HeldStartContext, type FollowHeldStart } from "./start/held.js";
import { ActionButton } from "./components/ActionButton.js";
import { WorkflowRefusal } from "./components/WorkflowRefusal.js";
import type { PendingRun } from "./builder/author.js";
import type { WorkflowVersionsHandoff } from "./handoffs.js";
import { WorkflowLibrary } from "./definitions/WorkflowLibrary.js";
import { useWorkflowFiles } from "./definitions/hooks/useWorkflowFiles.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import "./WorkflowsScreen.css";

import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useCatalogEditor } from "#renderer/registries/screens/hooks/useCatalogEditor.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { ScreenBack } from "#renderer/components/ScreenBack/ScreenBack.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { workflowRunsRoute, workflowsRunId } from "#renderer/routing/readers.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { AnswerFrame } from "#renderer/services/daemon/answers/press.js";
import { RunsStrip } from "./components/RunsStrip.js";
import { GoneSessionStepBackContext } from "./gone-session-step-back.js";
import { useGoneSessionStepBack } from "./hooks/useGoneSessionStepBack.js";
import { WorkflowCommandTargetsContext, type WorkflowCommandTargets } from "./command-target.js";
import { useWorkflowsScreen } from "./hooks/useWorkflowsScreen.js";
import { WorkflowServiceReadyContext } from "./service-ready.js";
import { RunPage } from "./runs/page/RunPage.js";
import { RunsTab } from "./runs/RunsTab.js";

const WorkflowBuilder = lazy(async () => ({
  default: (await import("./builder/WorkflowBuilder.js")).WorkflowBuilder,
}));

/** The workflows screen at the committed route, offering `commandTargets` to all it draws. */
export function WorkflowsScreen(props: {
  readonly context: ScreenContext;
  readonly commandTargets: WorkflowCommandTargets;
}): React.JSX.Element {
  const { bridge, route, hasServiceAnswered } = props.context;
  const starts = useRunStarts(bridge);
  const subject =
    route.kind === "workflows" && route.tab === "builder"
      ? route.definitionId === undefined
        ? "new"
        : `saved:${route.definitionId}`
      : undefined;
  const builderKey = useCatalogEditor(bridge, subject, hasServiceAnswered);
  return hasServiceAnswered || builderKey !== undefined ? (
    <WorkflowServiceReadyContext value={hasServiceAnswered}>
      <RunStartsContext value={starts}>
        <AnsweredWorkflowsScreen {...props} builderKey={builderKey} />
      </RunStartsContext>
    </WorkflowServiceReadyContext>
  ) : (
    <WorkflowsDestination
      route={props.context.route}
      frameStore={props.context.frameStore}
      definitionCount={undefined}
      runCount={undefined}
    />
  );
}

/** The screen once the service has answered: the tab row over the Runs tab's reads. */
function AnsweredWorkflowsScreen(props: {
  readonly context: ScreenContext;
  readonly commandTargets: WorkflowCommandTargets;
  readonly builderKey: string | undefined;
}): React.JSX.Element {
  const { frameStore, bridge } = props.context;
  const [missingRoute, setMissingRoute] = useState<ScreenContext["route"]>();
  const missing = useCallback(() => {
    frameStore.navigate(
      { kind: "workflows" },
      {
        afterCommit: () => {
          setMissingRoute(frameStore.getState().route);
        },
      },
    );
  }, [frameStore]);
  const [pendingRun, setPendingRun] = useState<PendingRun>();
  const consume = useCallback(() => {
    setCopy(undefined);
    setVersion(undefined);
    setPendingRun(undefined);
  }, []);
  const [versionFilter, setVersionFilter] = useState<WorkflowVersionsHandoff>();
  const [version, setVersion] = useState<WorkflowVersionsHandoff>();
  const [copy, setCopy] = useState<WorkflowRunReadResponse>();
  const clearFilter = useCallback(() => {
    setVersionFilter(undefined);
    const { route } = frameStore.getState();
    if (route.kind === "workflows" && route.tab === "runs" && route.definitionId !== undefined)
      frameStore.replaceRoute({ kind: "workflows", tab: "runs" });
  }, [frameStore]);
  const destinations = useContext(SessionDestinationsContext);
  const screen = useWorkflowsScreen(
    props.context,
    props.commandTargets.nextWaiting,
    versionFilter,
    clearFilter,
  );
  const starts = useRunStarts(bridge);
  const heldFailures = useSyncExternalStore(starts.subscribe, starts.failures);
  const { backToList, openRun } = screen;
  const isPaused = screen.feedState.kind === "open" && screen.feedState.pause.held;
  const destination = useReadScope(bridge, props.context.hasServiceAnswered ? "runs" : undefined);
  const followHeldStart = useCallback<FollowHeldStart>(
    (reply) => {
      if (isPaused) backToList();
      const owner = frameStore.getState().route;
      void reply.then((answer) => {
        if (destination.isAbandoned || frameStore.getState().route !== owner) return;
        if (answer.status === "served") {
          if (!isPaused) openRun(answer.value.workflowRunId);
          return;
        }
        const existing = readConflictingWorkflowRun(answer.refusal);
        if (existing !== undefined) openRun(existing);
      });
    },
    [backToList, destination, frameStore, isPaused, openRun],
  );
  function edit(
    definitionId?: string,
    selected?: WorkflowVersionsHandoff,
    run?: WorkflowRunReadResponse,
  ): void {
    frameStore.navigate(
      {
        kind: "workflows",
        tab: "builder",
        ...(definitionId === undefined ? {} : { definitionId }),
      },
      {
        afterCommit: () => {
          setVersion(selected);
          setCopy(run);
        },
      },
    );
  }
  const files = useWorkflowFiles(bridge, (id) => {
    screen.refreshDefinitions();
    edit(id);
  });
  const ask =
    destinations === undefined
      ? undefined
      : () => destinations.openDraft(undefined, "/workflow create ");
  const actions = (
    <Menu.Root>
      <HoverLabel text="Workflows actions" textRole="name" side="bottom">
        <Menu.Trigger className="meridian-workflows-tabs__actions">
          <Glyph name="more" />
        </Menu.Trigger>
      </HoverLabel>
      <OverlayMenuPopup className="meridian-workflow-popup meridian-workflows-actions">
        <Menu.Item onClick={() => edit()}>New workflow</Menu.Item>
        {files.importWorkflow && (
          <Menu.Item disabled={files.busy} onClick={files.importWorkflow}>
            Import…
          </Menu.Item>
        )}
        {ask !== undefined && <Menu.Item onClick={ask}>Ask a sidekick to build one</Menu.Item>}
      </OverlayMenuPopup>
    </Menu.Root>
  );
  const { listState, runCountState, openRunId } = screen;
  const folded = useWindowStore(frameStore, (state) => state.isFrameFolded);
  const { route } = props.context;
  const builderLoading =
    route.kind === "workflows" && route.tab === "builder" && route.definitionId !== undefined ? (
      <LoadingNotice clock={screen.sources.clock} title="Loading…" />
    ) : null;
  return (
    <WorkflowCommandTargetsContext.Provider value={props.commandTargets}>
      <WorkflowsDestination
        route={route}
        frameStore={props.context.frameStore}
        actions={props.context.hasServiceAnswered ? actions : undefined}
        followHeldStart={isPaused ? followHeldStart : undefined}
        definitionCount={screen.definitions?.length}
        runCount={runCountState.kind === "loaded" ? runCountState.value : undefined}
      >
        {route === missingRoute && (
          <AnnouncedLine element="p" words="That workflow is not here" politeness="polite" />
        )}
        {files.failure !== undefined && (
          <AnnouncedLine element="p" words={files.failure} politeness="assertive" />
        )}
        {heldFailures.map((failure) => (
          <div key={failure.key} className="meridian-workflow-line">
            <strong>{failure.name}</strong>
            <WorkflowRefusal
              action="start this run"
              refusal={failure.refusal}
              onTryAgain={
                failure.intent !== undefined && props.context.hasServiceAnswered
                  ? () => {
                      const reply = starts.retry(failure);
                      if (reply !== undefined) followHeldStart(reply);
                    }
                  : undefined
              }
            />
            <ActionButton onClick={() => starts.dismiss(failure)}>Dismiss</ActionButton>
          </div>
        ))}
        <Activity
          mode={route.kind === "workflows" && route.tab === undefined ? "visible" : "hidden"}
        >
          <WorkflowLibrary screen={screen} edit={edit} ask={ask} files={files} />
        </Activity>
        {route.kind === "workflows" && route.tab === "builder" ? (
          <Suspense fallback={builderLoading}>
            <WorkflowBuilder
              key={props.builderKey}
              loading={builderLoading}
              definitionId={route.definitionId}
              frameStore={frameStore}
              sources={screen.sources}
              definitions={screen.definitions}
              definitionsFailure={screen.namingRefusal.definitions}
              files={files}
              missing={missing}
              refresh={screen.refreshDefinitions}
              openRun={screen.openRun}
              copy={copy?.definitionId === route.definitionId ? copy : undefined}
              version={version?.definitionId === route.definitionId ? version : undefined}
              pendingRun={
                pendingRun?.routeWriteCount === frameStore.getState().routeWriteCount
                  ? pendingRun
                  : undefined
              }
              afterCreate={setPendingRun}
              onConsume={consume}
              showRuns={(filter) => {
                frameStore.navigate(
                  { kind: "workflows", tab: "runs" },
                  {
                    afterCommit: () => {
                      setVersionFilter(filter);
                    },
                  },
                );
              }}
            />
          </Suspense>
        ) : (
          route.kind === "workflows" &&
          route.tab === "runs" && (
            <>
              <Activity mode={folded && openRunId !== undefined ? "hidden" : "visible"}>
                <RunsStrip
                  nextWaiting={screen.nextWaiting}
                  readAttentionAgain={screen.readAttentionAgain}
                  isRunPageOpen={openRunId !== undefined}
                  onOpenRun={screen.openRun}
                  feedState={screen.feedState}
                  pauseAct={screen.pauseAct}
                  onSetPaused={screen.setPaused}
                />
              </Activity>
              <Activity mode={openRunId === undefined ? "visible" : "hidden"}>
                <RunsTab
                  listAsk={screen.listAsk}
                  listState={listState}
                  runCountState={runCountState}
                  readListAgain={screen.readListAgain}
                  onLoadEarlier={screen.loadEarlierRuns}
                  attentionState={screen.attentionState}
                  readAttentionAgain={screen.readAttentionAgain}
                  definitions={screen.definitions ?? []}
                  namingRefusal={screen.namingRefusal}
                  filters={screen.filters}
                  payerOf={screen.payerOf}
                  bridge={screen.sources.bridge}
                  onOpenRun={screen.openRun}
                  answeredCount={screen.answeredCount}
                  isRunMissing={screen.isRunMissing}
                  isLive={screen.feedState.kind === "open"}
                />
              </Activity>
              {openRunId !== undefined && (
                <RunPage
                  isFolded={folded}
                  key={openRunId}
                  sources={screen.sources}
                  workflowRunId={openRunId}
                  definitions={screen.definitions}
                  payerOf={screen.payerOf}
                  onOpenRun={screen.openRun}
                  onBackToList={screen.backToList}
                  onOpenSession={screen.openSession}
                  onOpenMessage={screen.openMessage}
                  onOpenWorkflow={screen.openWorkflow}
                  onOpenReview={screen.openReview}
                  onShowVersion={(handoff) => {
                    edit(handoff.definitionId, handoff);
                  }}
                  onCopyRun={(run) => {
                    edit(run.definitionId, undefined, run);
                  }}
                  onRunMissing={screen.onRunMissing}
                  onAnswered={screen.onAnswered}
                />
              )}
            </>
          )
        )}
      </WorkflowsDestination>
    </WorkflowCommandTargetsContext.Provider>
  );
}

/**
 * The destination's frame: the tab row, with the Runs count once read, over the Runs tab; after a
 * step back off a gone session, its line at the top of the body unless the control pressed holds
 * it.
 */
function WorkflowsDestination(props: {
  readonly route: AppRoute;
  readonly frameStore: WindowStore;
  readonly runCount: number | undefined;
  readonly definitionCount: number | undefined;
  readonly actions?: React.ReactNode;
  readonly followHeldStart?: FollowHeldStart | undefined;
  readonly children?: React.ReactNode;
}): React.JSX.Element {
  const folded = useWindowStore(props.frameStore, (state) => state.isFrameFolded);
  const detail =
    folded &&
    (workflowsRunId(props.route) !== undefined ||
      (props.route.kind === "workflows" && props.route.tab === "builder"));
  const isOnRunsTab = props.route.kind === "workflows" && props.route.tab === "runs";
  const destinationScrollbarRef = useDrawOverlayScrollbar<HTMLDivElement>();
  // A run's page reading its run places the line once it has drawn; before the service answers
  // no page is drawn.
  const awaitsRunPage = workflowsRunId(props.route) !== undefined && props.children !== undefined;
  const { stepBack, bodyTopRaise } = useGoneSessionStepBack(props.frameStore, awaitsRunPage);
  return (
    <div className="meridian-workflows-destination" ref={destinationScrollbarRef}>
      {detail && (
        <div className="meridian-workflows-back">
          <ScreenBack
            label="Workflows"
            accessibleName="Back to Workflows"
            onBack={() => {
              props.frameStore.navigate(
                isOnRunsTab ? workflowRunsRoute(undefined) : { kind: "workflows" },
              );
            }}
          />
        </div>
      )}
      <nav className="meridian-workflows-tabs" aria-label="Workflows" inert={detail}>
        <h1>Workflows</h1>
        <RouteLink
          navigation={props.frameStore}
          className="meridian-workflows-tabs__tab"
          route={
            props.route.kind === "workflows" && props.route.tab === "builder"
              ? props.route
              : { kind: "workflows", tab: "builder" }
          }
          aria-current={
            props.route.kind === "workflows" && props.route.tab === "builder" ? "page" : undefined
          }
        >
          <Glyph name="workflow" />
          Builder
        </RouteLink>
        <RouteLink
          navigation={props.frameStore}
          className="meridian-workflows-tabs__tab"
          route={{ kind: "workflows" }}
          aria-current={
            props.route.kind === "workflows" && props.route.tab === undefined ? "page" : undefined
          }
        >
          <Glyph name="workspace" />
          Workflows
          {props.definitionCount !== undefined && (
            <span className="meridian-workflows-tabs__count">
              <WireFigure value={formatCount(props.definitionCount)} />
            </span>
          )}
        </RouteLink>
        <RouteLink
          navigation={props.frameStore}
          className="meridian-workflows-tabs__tab"
          route={{ kind: "workflows", tab: "runs" }}
          aria-current={isOnRunsTab ? "page" : undefined}
        >
          <Glyph name="clock" />
          Runs
          {props.runCount === undefined ? null : (
            <span className="meridian-workflows-tabs__count">
              <WireFigure value={formatCount(props.runCount)} />
            </span>
          )}
        </RouteLink>
        {props.actions}
      </nav>
      {bodyTopRaise === undefined ? null : (
        <div className="meridian-workflows-destination__gone-session">
          <MissingTargetLine target={bodyTopRaise.target} raisedKey={bodyTopRaise.raisedKey} />
        </div>
      )}
      <GoneSessionStepBackContext.Provider value={stepBack}>
        <HeldStartContext.Provider value={props.followHeldStart}>
          <AnswerFrame value={props.frameStore}>{props.children}</AnswerFrame>
        </HeldStartContext.Provider>
      </GoneSessionStepBackContext.Provider>
    </div>
  );
}
