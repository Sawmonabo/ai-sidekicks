import { Tabs } from "@base-ui/react/tabs";
import { useState } from "react";

import type { WorkflowDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { WORKFLOW_STEP_TABS } from "@ai-sidekicks/contracts/workflow/run/step/methods";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { WorkflowRefusal } from "#renderer/features/workflows/components/WorkflowRefusal.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorkflowCall } from "#renderer/features/workflows/hooks/useWorkflowCall.js";
import { useWorkflowChecks } from "#renderer/features/workflows/param-form/hooks/useWorkflowChecks.js";
import { costFigures } from "#renderer/features/workflows/runs/cost.js";
import type { PayerReading } from "#renderer/lib/provider-accounts/listing.js";
import { restartLabel, STEP_STATUS_WORDS } from "#renderer/features/workflows/words.js";
import {
  retryAvailability,
  type RunControlAvailability,
} from "#renderer/features/workflows/runs/controls.js";
import {
  isPersonWaitCause,
  nodePasses,
  type NodePass,
} from "#renderer/features/workflows/runs/steps.js";
import type { HeldStepAnswer } from "../held-answer.js";
import { stepKeyText, type StepAddress } from "../address.js";
import { pinAvailability, readPinnedItems } from "../pin.js";
import { RunControl } from "#renderer/features/workflows/components/RunControl.js";
import { useGoneSessionLine } from "#renderer/features/workflows/hooks/useGoneSessionLine.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import type {
  SessionPointerControl,
  SessionPointerOutcome,
} from "#renderer/features/workflows/open-session.js";
import type { ReviewOpener } from "../../components/OpenInReview.js";
import { findDocumentNode } from "../../document-node.js";
import type { RunDocumentRead } from "../../hooks/useRunDocument.js";
import { StepBlocker } from "./StepBlocker.js";
import type { RunArtifacts } from "../../hooks/useRunArtifacts.js";
import { StepError } from "./StepError.js";
import type { StepPayloadView } from "./StepPayload.js";
import { StepPayloadTab } from "./StepPayloadTab.js";
import { StepRecordTab } from "./StepRecordTab.js";
import { ActionButton } from "#renderer/features/workflows/components/ActionButton.js";
import { StepPermission } from "#renderer/features/workflows/components/StepPermission.js";

/** One of the step panel's tabs. */
type StepTab = (typeof WORKFLOW_STEP_TABS)[number];

const STEP_TAB_LABELS: Readonly<Record<StepTab, string>> = {
  input: "Input",
  output: "Output",
  log: "Logs",
  cost: "Cost",
  error: "Error",
};

/** What the step panel draws one node's steps from, and where its acts lead. */
export interface StepPanelProps {
  readonly run: WorkflowRunReadResponse;
  /** The run's pinned version and the versions whose step data it reused. */
  readonly documents:
    | Pick<Extract<RunDocumentRead, { kind: "read" }>, "versions" | "versionNumbers">
    | undefined;
  readonly kinds: readonly WorkflowNodeKindSpec[] | undefined;
  readonly nodeId: string;
  readonly selectedExecution: number | undefined;
  readonly onSelectExecution: (index: number) => void;
  readonly nodeName: (nodeId: string) => string;
  readonly payerOf: (providerAccountId: string) => PayerReading;
  readonly bridge: PlatformBridge;
  /** The instant a receipt's day is counted from. */
  readonly nowMs: number;
  /** The answers this sitting gave, by step. */
  readonly answers: ReadonlyMap<string, HeldStepAnswer>;
  /** Called with the step and its answer once the daemon has taken it. */
  readonly onAnswered: (step: StepAddress, answer: HeldStepAnswer) => void;
  readonly onCopyRun: (run: WorkflowRunReadResponse) => void;
  readonly onOpenRun: (workflowRunId: string) => void;
  readonly onOpenArtifact: RunArtifacts["open"];
  readonly onOpenReview: ReviewOpener;
  /** Open a session, unless the background service answers it no longer exists. */
  readonly onOpenSession: (
    sessionId: string,
    pressedControl: SessionPointerControl,
  ) => Promise<SessionPointerOutcome>;
  readonly onClose: () => void;
}

/**
 * The step panel beside the graph: one of the picked node's steps — the latest until a person
 * picks another pass or attempt — how to answer it where it waits on a person, the run it called
 * where it called one, its input, output, logs, cost and error, each in a Table and a JSON view,
 * and the acts on it: `Retry from this step`, the run's Keep mark,
 * `Pin this output as builder test data` and, on a failed step, `Fix in a fresh session`. It opens
 * on Output, or on Error where the step failed. A node the run never reached reads `Not reached`
 * on its chip, and its acts keep their place, refusing in words.
 */
export function StepPanel(props: StepPanelProps): React.JSX.Element {
  const { run, nodeId } = props;
  const passes = nodePasses(run.steps, nodeId);
  const picked =
    passes.find((entry) => entry.step.executionIndex === props.selectedExecution) ?? passes.at(-1);
  const step = picked?.step;
  const name = props.nodeName(nodeId);
  const panelScrollbarRef = useDrawOverlayScrollbar<HTMLDivElement>();
  return (
    <aside className="meridian-workflow-step" aria-label="Step panel">
      <div className="meridian-workflow-step__scroller" ref={panelScrollbarRef}>
        <header className="meridian-workflow-step__head">
          <h3 className="meridian-workflow-step__name">{name}</h3>
          {step === undefined ? <Chip label="Not reached" /> : <StepStateChip step={step} />}
          {passes.length > 1 && picked !== undefined ? (
            <select
              className="meridian-workflow-step__execution"
              aria-label="Execution"
              value={picked.step.executionIndex}
              onChange={(event) => {
                props.onSelectExecution(Number(event.currentTarget.value));
              }}
            >
              {passes.map((entry) => (
                <option key={entry.step.executionIndex} value={entry.step.executionIndex}>
                  {executionWords(entry, passes)}
                </option>
              ))}
            </select>
          ) : step === undefined || step.attempt === 1 ? null : (
            <span className="meridian-workflow-step__attempt">
              Attempt <WireFigure value={formatCount(step.attempt)} />
            </span>
          )}
          <ActionButton aria-label="Close step panel" onClick={props.onClose}>
            Close
          </ActionButton>
        </header>
        {picked === undefined ? (
          <StepActs {...props} step={undefined} document={undefined} />
        ) : (
          <StepBody
            {...props}
            step={picked.step}
            execution={executionWords(picked, passes)}
            key={stepKeyText(picked.step)}
          />
        )}
      </div>
    </aside>
  );
}

function StepBody(
  props: StepPanelProps & { readonly step: WorkflowStep; readonly execution: string },
): React.JSX.Element {
  const { run, step, bridge } = props;
  const [selectedTab, setTab] = useState<StepTab>();
  const tab = selectedTab ?? (step.status === "failed" ? "error" : "output");
  const [view, setView] = useState<StepPayloadView>("table");
  const versionId = step.reusedVersionId ?? run.workflowVersionId;
  const document = props.documents?.versions.get(versionId);
  const versionNumber = props.documents?.versionNumbers.get(versionId);
  const node = findDocumentNode(document, step.nodeId);
  const kind = node?.kind;
  const currentName = props.nodeName(step.nodeId);
  const sources = sourceWords(run, step, props.nodeName);
  if (step.reusedVersionId !== undefined) {
    const data = step.pinHash === undefined ? "output" : "pinned data";
    const from = node !== undefined && node.name !== currentName ? `${node.name} in ` : "";
    sources.unshift(
      versionNumber === undefined
        ? [`Reused ${data} from an earlier run.`]
        : [`Reused ${data} from ${from}version v`, { wire: formatCount(versionNumber) }, "."],
    );
  } else if (step.pinHash !== undefined) {
    sources.unshift(["This step used pinned data."]);
  }
  const childRunId = step.childWorkflowRunId;
  const label = `${STEP_TAB_LABELS[tab]} of ${currentName}`;
  const artifactLabel = `${label} · ${props.execution} · ${STEP_STATUS_WORDS[step.status]}`;

  return (
    <>
      {step.status === "stopped" ? (
        <p className="meridian-workflow-step__note">{restartLabel(kind)}</p>
      ) : null}
      {step.permissionLevel !== undefined && <StepPermission step={step} document={document} />}
      {sources.map((source, index) => (
        <p key={index} className="meridian-workflow-step__note">
          <FigureSentence parts={source} />
        </p>
      ))}
      {childRunId === undefined ? null : (
        <button
          type="button"
          className="meridian-workflow-run__link meridian-link-button"
          onClick={() => {
            props.onOpenRun(childRunId);
          }}
        >
          Open the child run
        </button>
      )}
      <StepBlocker
        run={run}
        step={step}
        nodeKind={kind}
        answer={props.answers.get(stepKeyText(step))}
        nowMs={props.nowMs}
        bridge={bridge}
        onAnswered={(answer) => {
          props.onAnswered(step, answer);
        }}
        onOpenReview={props.onOpenReview}
      />
      <Tabs.Root
        value={tab}
        onValueChange={(next: StepTab) => {
          setTab(next);
        }}
      >
        <Tabs.List className="meridian-workflow-step__tabs" aria-label="Step data">
          {WORKFLOW_STEP_TABS.map((candidate) => (
            <Tabs.Tab key={candidate} value={candidate} className="meridian-workflow-step__tab">
              {STEP_TAB_LABELS[candidate]}
            </Tabs.Tab>
          ))}
        </Tabs.List>
        <Tabs.Panel value={tab} className="meridian-workflow-step__tab-body">
          <div className="meridian-workflow-step__views">
            <ViewToggle view={view} onChange={setView} />
            <ActionButton onClick={() => props.onOpenArtifact(step, tab, artifactLabel)}>
              Open as artifact
            </ActionButton>
          </div>
          {tab === "output" && step.advisories !== undefined && step.advisories.length > 0 ? (
            <ul className="meridian-workflow-step__advisories" aria-label="Advisories">
              {step.advisories.map((advisory, index) => (
                <li key={index}>{advisory}</li>
              ))}
            </ul>
          ) : null}
          {tab === "input" || tab === "output" || tab === "log" ? (
            <StepPayloadTab
              key={tab}
              bridge={bridge}
              step={step}
              which={tab}
              view={view}
              label={label}
            />
          ) : null}
          {tab === "cost" ? (
            <StepRecordTab stored={step.cost} view={view} label={label}>
              <p className="meridian-workflow-step__note">
                <FigureSentence parts={costFigures(step.cost, props.payerOf)} />
              </p>
            </StepRecordTab>
          ) : null}
          {tab === "error" ? (
            <StepRecordTab stored={step.error} view={view} label={label}>
              <StepError step={step} />
            </StepRecordTab>
          ) : null}
        </Tabs.Panel>
      </Tabs.Root>
      <StepActs {...props} step={step} document={document} />
    </>
  );
}

/**
 * The acts on a node's step, standing whatever the run's state and whether the node ran:
 * `Retry from this step`, the run's Keep mark, `Pin this output as builder test data` and, on a
 * failed step, `Fix in a fresh session`. Each one the state does not allow refuses in words, and a
 * press the daemon refuses shows its words in place. A pin that lands is announced, and its label
 * stays, since a pin can be repeated. A pin still reading its artifact when the panel closes stops
 * there and sends nothing.
 */
function StepActs(
  props: StepPanelProps & {
    readonly step: WorkflowStep | undefined;
    readonly document: WorkflowDocument | undefined;
  },
) {
  const { run, step, bridge } = props;
  const checks = useWorkflowChecks(step !== undefined);
  const goneFixSessionLine = useGoneSessionLine("step-fix-session");
  // Each press is a new retry, so each carries a key of its own.
  const retry = useWorkflowCall(
    (source: WorkflowStep) =>
      callDaemon(bridge, "workflow.run.retry", {
        workflowRunId: run.workflowRunId,
        fromNodeId: source.nodeId,
        clientIdempotencyKey: crypto.randomUUID(),
      }),
    (retried) => {
      props.onOpenRun(retried.workflowRunId);
    },
    props.onOpenRun,
  );
  const fix = useWorkflowCall(
    (failed: WorkflowStep) =>
      callDaemon(bridge, "workflow.fixSession.create", {
        workflowRunId: failed.workflowRunId,
        nodeId: failed.nodeId,
        attempt: failed.attempt,
        executionIndex: failed.executionIndex,
      }),
    (created) => {
      goneFixSessionLine.follow(props.onOpenSession(created.sessionId, "step-fix-session"));
    },
  );
  const keep = useWorkflowCall((next: boolean) =>
    callDaemon(bridge, "workflow.run.keep.update", {
      workflowRunId: run.workflowRunId,
      keep: next,
    }),
  );
  const announce = useAnnounce();
  const pinScope = useReadScope(bridge, `${run.workflowRunId}/${props.nodeId}/pin`);
  const pin = useWorkflowCall(
    (ran: WorkflowStep) => pinOutput(bridge, run, ran, pinScope.openRound().signal),
    () => {
      announce(`${props.nodeName(props.nodeId)} output pinned onto the builder`);
    },
  );
  const fixSessionId = run.fixSessionId;
  return (
    <div className="meridian-workflow-step__acts" ref={goneFixSessionLine.controlRef}>
      <RunControl
        label="Retry from this step"
        availability={step === undefined ? RETRY_NOT_REACHED : retryAvailability(run, step)}
        act={retry.state}
        onPress={() => {
          if (step !== undefined) {
            retry.take(step);
          }
        }}
      />
      <span className="meridian-workflow-run__control">
        <label className="meridian-workflow-run__keep">
          <input
            type="checkbox"
            checked={run.keep}
            disabled={keep.state.kind === "sending"}
            onChange={(event) => {
              keep.take(event.currentTarget.checked);
            }}
          />
          Keep
        </label>
        {keep.state.kind === "refused" ? (
          <WorkflowRefusal action="change Keep" refusal={keep.state.refusal} />
        ) : null}
      </span>
      <RunControl
        label="Pin this output as builder test data"
        availability={
          step === undefined
            ? PIN_NOT_REACHED
            : pinAvailability(
                props.document,
                step,
                checks.state === "ready" ? props.kinds : undefined,
              )
        }
        act={pin.state}
        onPress={() => {
          if (step !== undefined) {
            pin.take(step);
          }
        }}
      />
      <ActionButton onClick={() => props.onCopyRun(run)}>
        Copy this run into the builder
      </ActionButton>
      {step?.status === "failed" ? (
        <RunControl
          label="Fix in a fresh session"
          availability={{ kind: "allowed" }}
          act={fix.state}
          onPress={() => {
            // One fix session per run: once it exists, the press opens it again.
            if (fixSessionId === undefined) {
              fix.take(step);
            } else {
              goneFixSessionLine.follow(props.onOpenSession(fixSessionId, "step-fix-session"));
            }
          }}
        />
      ) : null}
      {goneFixSessionLine.line === undefined ? null : (
        <MissingTargetLine {...goneFixSessionLine.line} />
      )}
    </div>
  );
}

/** What the step's acts refuse with on a node the run never reached. */
const RETRY_NOT_REACHED: RunControlAvailability = {
  kind: "refused",
  reason: "Retry · this step was not reached",
};
const PIN_NOT_REACHED: RunControlAvailability = {
  kind: "refused",
  reason: "Pin · this step was not reached",
};

function ViewToggle(props: {
  readonly view: StepPayloadView;
  readonly onChange: (view: StepPayloadView) => void;
}): React.JSX.Element {
  return (
    <div className="meridian-workflow-step__views" role="group" aria-label="View">
      {(["table", "json"] as const).map((candidate) => (
        <button
          key={candidate}
          type="button"
          aria-pressed={props.view === candidate}
          className="meridian-workflow-step__view"
          onClick={() => {
            props.onChange(candidate);
          }}
        >
          {candidate === "table" ? "Table" : "JSON"}
        </button>
      ))}
    </div>
  );
}

function StepStateChip(props: { readonly step: WorkflowStep }): React.JSX.Element {
  const { step } = props;
  const isPersonWait = step.status === "waiting" && isPersonWaitCause(step.waitCause);
  return (
    <Chip
      tone={
        step.status === "failed"
          ? "failure"
          : isPersonWait
            ? "attention"
            : step.status === "running"
              ? "accent"
              : "neutral"
      }
      label={STEP_STATUS_WORDS[step.status]}
    />
  );
}

/** A pass or attempt as the execution picker names it: `Run 2 · attempt 3`. */
function executionWords(entry: NodePass, passes: readonly NodePass[]): string {
  const attempt = formatCount(entry.step.attempt);
  if (!passes.some((candidate) => candidate.pass > 1)) {
    return `Attempt ${attempt}`;
  }
  const run = `Run ${formatCount(entry.pass)}`;
  return entry.step.attempt === 1 ? run : `${run} · attempt ${attempt}`;
}

/**
 * The executed source edge of each input: the step that fed it, the output it came from, the
 * pass of the source's node where it ran more than one, and the execution, so a step fed by the
 * third pass of a loop says `run 3`.
 */
function sourceWords(
  run: WorkflowRunReadResponse,
  step: WorkflowStep,
  nodeName: (nodeId: string) => string,
): (readonly FigureSentencePart[])[] {
  return step.source.flatMap((source) => {
    if (source === null) {
      return [];
    }
    const passes = nodePasses(run.steps, source.nodeId);
    const fed = passes.find((entry) => entry.step.executionIndex === source.executionIndex);
    // The pass is the app's own count of the source node's runs; the rest is the edge as sent.
    const pass: readonly FigureSentencePart[] =
      fed !== undefined && passes.some((entry) => entry.pass > 1)
        ? [`, run ${formatCount(fed.pass)}`]
        : [];
    return [
      [
        `Fed by ${nodeName(source.nodeId)} output `,
        { wire: formatCount(source.outputIndex) },
        ...pass,
        " (execution ",
        { wire: formatCount(source.executionIndex) },
        ")",
      ],
    ];
  });
}

/**
 * Pin the step's output onto its node as builder test data: its items as stored, read from its
 * artifact where it was kept as one, refused when any of them carries a file. A read `signal`
 * ended stops the pin before anything is sent.
 */
async function pinOutput(
  bridge: PlatformBridge,
  run: WorkflowRunReadResponse,
  step: WorkflowStep,
  signal: AbortSignal,
): Promise<DaemonReply<unknown>> {
  const read = await readPinnedItems(bridge, step, signal);
  if (read.status === "refused") {
    return read;
  }
  return callDaemon(bridge, "workflow.pinData.update", {
    definitionId: run.definitionId,
    nodeId: step.nodeId,
    items: read.value,
  });
}
