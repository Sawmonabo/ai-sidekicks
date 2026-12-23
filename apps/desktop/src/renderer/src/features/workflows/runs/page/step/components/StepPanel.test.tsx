// Pinning uses the stored step output, and a run with a fix session reopens that same session.

import type {
  WorkflowBinaryRef,
  WorkflowItem,
} from "@ai-sidekicks/contracts/workflow/definition/item";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { WorkflowDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import type {
  WorkflowStep,
  WorkflowStepProcessExit,
} from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { bridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { inlinePayloadRead } from "#test/helpers/artifact-list-readers.js";
import { bridgeAnswering, type RecordedDaemonCall } from "#test/helpers/fixture/bridge.js";
import { WORKFLOW_FIXTURE_NOW_MS } from "#fixtures/data/workflow/clock.js";
import {
  WORKFLOW_DEFINITION_RECORDS,
  WORKFLOW_RUN_IDS,
  WORKFLOW_RUN_RECORDS,
} from "#fixtures/data/workflow/run/records.js";
import { withoutWait } from "#fixtures/data/workflow/run/writes.js";
import type { SessionPointerOutcome } from "#renderer/features/workflows/open-session.js";
import { StepPanel } from "./StepPanel.js";

const OUTPUT_ARTIFACT = "019b7a20-0280-75e5-8510-ada11a5a5999" as ArtifactId;

const FILE_REF: WorkflowBinaryRef = {
  artifactId: "0190f5c2-7d3e-7a10-9b2c-3d4e5f60718a" as ArtifactId,
  mimeType: "text/plain",
  fileName: "build-17.log",
  size: 14_336,
};

function fixtureRun(workflowRunId: string): WorkflowRunReadResponse {
  const record = WORKFLOW_RUN_RECORDS.find((run) => run.read.workflowRunId === workflowRunId);
  if (record === undefined) {
    throw new Error(`the fixture daemon holds no run ${workflowRunId}`);
  }
  return record.read;
}

/** The failed run's summary step, as one record of `node` at `status` with the given members. */
function summaryRecord(
  run: WorkflowRunReadResponse,
  members: Partial<Pick<WorkflowStep, SummaryMember>> &
    ({ status: "failed"; processExit?: WorkflowStepProcessExit } | { status: "succeeded" }),
): WorkflowStep {
  const summary = run.steps.find((step) => step.nodeId === "summary");
  if (summary === undefined) {
    throw new Error("the fixture's failed run has no summary step");
  }
  const { error: _error, processExit: _exit, ...bare } = withoutWait(summary, members.status);
  return { ...bare, ...members };
}

type SummaryMember = "executionIndex" | "attempt" | "error" | "cost" | "advisories" | "outputRef";

/** The panel over `nodeId`; every payload read answers empty, every other call as the fixture. */
function renderPanel(
  run: WorkflowRunReadResponse,
  options: {
    readonly document?: WorkflowDocument;
    readonly artifactText?: string;
    readonly onOpenSession?: (sessionId: string) => Promise<SessionPointerOutcome>;
  } = {},
): readonly RecordedDaemonCall[] {
  const { bridge, calls } = bridgeAnswering(async (call, passThrough) => {
    if (call.method === "workflow.step.read") {
      const { nodeId, executionIndex, which } = call.params as Record<string, unknown>;
      return { nodeId, executionIndex, which, payload: { kind: "inline", items: [] } };
    }
    if (call.method === "artifact.read" && options.artifactText !== undefined) {
      return inlinePayloadRead(OUTPUT_ARTIFACT, options.artifactText);
    }
    return passThrough();
  });
  render(
    <LiveAnnouncerProvider>
      <StepPanel
        run={run}
        document={options.document}
        nodeId="summary"
        nodeKind={() => undefined}
        nodeName={(nodeId) => nodeId}
        payerOf={() => ({ kind: "unread" })}
        bridge={bridge}
        nowMs={WORKFLOW_FIXTURE_NOW_MS}
        answers={new Map()}
        onAnswered={() => undefined}
        onCopyRun={() => undefined}
        onOpenRun={() => undefined}
        onOpenArtifact={() => undefined}
        onOpenReview={() => Promise.resolve("opened")}
        onOpenSession={options.onOpenSession ?? (() => Promise.resolve("opened"))}
        onClose={() => undefined}
      />
    </LiveAnnouncerProvider>,
    { wrapper: bridgeWrapper(bridge) },
  );
  return calls;
}

describe("the step panel", () => {
  it("pins output as stored, read from its artifact, and refuses a file or a second output", async () => {
    const succeeded = fixtureRun(WORKFLOW_RUN_IDS.failed);
    const withOutput = (outputRef: WorkflowStep["outputRef"]): WorkflowRunReadResponse => ({
      ...succeeded,
      steps: [summaryRecord(succeeded, { status: "succeeded", attempt: 1, outputRef })],
    });
    const items: WorkflowItem[] = [{ json: { summary: "Two cases skipped." } }];
    const artifactOutput = {
      kind: "artifact",
      artifactId: OUTPUT_ARTIFACT,
      sizeBytes: 90_000,
      itemCount: 1,
    } as const;

    const calls = renderPanel(withOutput(artifactOutput), { artifactText: JSON.stringify(items) });
    fireEvent.click(screen.getByRole("button", { name: "Pin this output as builder test data" }));
    await waitFor(() => {
      expect(calls.filter((call) => call.method === "workflow.pinData.update")).toStrictEqual([
        {
          method: "workflow.pinData.update",
          params: { definitionId: succeeded.definitionId, nodeId: "summary", items },
        },
      ]);
    });
    await waitFor(() => {
      expect(document.querySelector('[data-live-region="polite"]')?.textContent).toBe(
        "summary output pinned onto the builder",
      );
    });
    expect(
      screen.getByRole("button", { name: "Pin this output as builder test data" }),
    ).toBeDefined();
    cleanup();

    const fileItems: WorkflowItem[] = [
      { json: { log: "build-17.log" }, binary: { data: FILE_REF } },
    ];
    const fileCalls = renderPanel(withOutput(artifactOutput), {
      artifactText: JSON.stringify(fileItems),
    });
    fireEvent.click(screen.getByRole("button", { name: "Pin this output as builder test data" }));
    expect(
      await screen.findByText("Output that carries a file cannot be pinned as test data."),
    ).toBeDefined();
    expect(fileCalls.some((call) => call.method === "workflow.pinData.update")).toBe(false);
    cleanup();

    renderPanel(withOutput({ kind: "inline", items: fileItems }));
    expect(
      screen
        .getByRole("button", { name: "Pin this output as builder test data" })
        .getAttribute("aria-disabled"),
    ).toBe("true");
    cleanup();

    const version = WORKFLOW_DEFINITION_RECORDS.flatMap((record) => record.versions)[0];
    if (version === undefined) {
      throw new Error("the fixture daemon holds no saved version");
    }
    const twoOutputs: WorkflowDocument = {
      ...version.document,
      edges: ["0", "1"].map((port) => ({
        id: `summary-${port}`,
        source: "summary" as WorkflowStep["nodeId"],
        sourceHandle: `outputs/main/${port}`,
        target: "next" as WorkflowStep["nodeId"],
        targetHandle: "inputs/main/0",
      })),
    };
    renderPanel(withOutput({ kind: "inline", items }), { document: twoOutputs });
    expect(screen.getByText("Only a step with one main output can be pinned")).toBeDefined();
  });

  it("opens the run's fix session again rather than making a second one", () => {
    const failed = fixtureRun(WORKFLOW_RUN_IDS.failed);
    const fixSessionId = "019b7a00-0280-75e5-8510-ada11a5a3009" as SessionId;
    const opened: string[] = [];
    const calls = renderPanel(
      { ...failed, fixSessionId },
      {
        onOpenSession: (sessionId) => {
          opened.push(sessionId);
          return Promise.resolve("opened");
        },
      },
    );

    fireEvent.click(screen.getByRole("button", { name: "Fix in a fresh session" }));
    expect(opened).toStrictEqual([fixSessionId]);
    expect(calls.some((call) => call.method === "workflow.fixSession.create")).toBe(false);
  });
});
