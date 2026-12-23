// Pinning uses the stored step output, and a run with a fix session reopens that same session.

import type {
  WorkflowBinaryRef,
  WorkflowItem,
} from "@ai-sidekicks/contracts/workflow/definition/item";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type {
  WorkflowDocument,
  WorkflowVersionId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { bridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { inlinePayloadRead } from "#test/helpers/artifact-list-readers.js";
import { bridgeAnswering, type RecordedDaemonCall } from "#test/helpers/fixture/bridge.js";
import { WORKFLOW_FIXTURE_NOW_MS } from "#fixtures/data/workflow/clock.js";
import { singleOutput } from "#fixtures/data/workflow/run/seeds.js";
import { workflowVersionIdOf } from "#fixtures/data/workflow/definitions.js";
import {
  WORKFLOW_DEFINITION_RECORDS,
  WORKFLOW_RUN_IDS,
  WORKFLOW_RUN_RECORDS,
} from "#fixtures/data/workflow/run/records.js";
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

/** The panel over `nodeId`; every payload read answers empty, every other call as the fixture. */
function renderPanel(
  run: WorkflowRunReadResponse,
  options: {
    readonly document?: WorkflowDocument;
    readonly source?: { id: WorkflowVersionId; document: WorkflowDocument };
    readonly kinds?: WorkflowNodeKindSpec[];
    readonly artifactText?: string;
    readonly onOpenSession?: (sessionId: string) => Promise<SessionPointerOutcome>;
  } = {},
): readonly RecordedDaemonCall[] {
  const versions = new Map<WorkflowVersionId, WorkflowDocument>();
  if (options.source !== undefined) versions.set(options.source.id, options.source.document);
  if (options.document !== undefined) versions.set(run.workflowVersionId, options.document);
  const versionNumbers = new Map([...versions.keys()].map((id, index) => [id, index + 1]));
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
        documents={{ versions, versionNumbers }}
        kinds={options.kinds}
        nodeId="summary"
        selectedExecution={undefined}
        onSelectExecution={() => undefined}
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
    const succeeded = fixtureRun(WORKFLOW_RUN_IDS.succeeded);
    const step = succeeded.steps.find((entry) => entry.nodeId === "summary");
    if (step?.status !== "succeeded") throw new Error("the summary step must have succeeded");
    const withOutput = (outputRef: WorkflowStep["outputRef"]): WorkflowRunReadResponse => ({
      ...succeeded,
      steps: [{ ...step, ...singleOutput(outputRef) }],
    });
    const items: WorkflowItem[] = [{ json: { summary: "Two cases skipped." } }];
    const artifactOutput = {
      kind: "artifact",
      artifactId: OUTPUT_ARTIFACT,
      sizeBytes: 90_000,
      itemCount: 1,
    } as const;

    const earlier = workflowVersionIdOf(succeeded.definitionId, 1);
    const version = WORKFLOW_DEFINITION_RECORDS.flatMap((record) => record.versions).find(
      (entry) => entry.versionId === earlier,
    );
    if (version === undefined) throw new Error("the fixture daemon holds no saved version");
    const summary: WorkflowNodeKindSpec = {
      kind: "files.write",
      version: 1,
      displayName: "Save the notes",
      category: "files",
      description: "Write a file",
      icon: "workflow",
      inputs: [{ type: "main", id: "inputs/main/0", label: "Input" }],
      outputs: [{ type: "main", id: "outputs/main/0", label: "Output" }],
      outputsDeriveFromParams: false,
      params: [],
    };
    const pinned: WorkflowDocument = {
      ...version.document,
      nodes: version.document.nodes.map((node) =>
        node.id === "summary" ? { ...node, onError: "continueErrorOutput" } : node,
      ),
    };
    const options = { document: pinned, kinds: [summary] };
    const calls = renderPanel(withOutput(artifactOutput), {
      ...options,
      artifactText: JSON.stringify(items),
    });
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
      ...options,
      artifactText: JSON.stringify(fileItems),
    });
    fireEvent.click(screen.getByRole("button", { name: "Pin this output as builder test data" }));
    expect(
      await screen.findByText("Output that carries a file cannot be pinned as test data."),
    ).toBeDefined();
    expect(fileCalls.some((call) => call.method === "workflow.pinData.update")).toBe(false);
    cleanup();

    renderPanel(withOutput({ kind: "inline", items: fileItems }), options);
    expect(
      screen
        .getByRole("button", { name: "Pin this output as builder test data" })
        .getAttribute("aria-disabled"),
    ).toBe("true");
    cleanup();

    const output = withOutput({ kind: "inline", items });
    renderPanel(output, { document: pinned, kinds: [{ ...summary, version: 2 }] });
    expect(screen.getByText("This step’s outputs are unavailable")).toBeDefined();
    cleanup();

    const twoOutputs: WorkflowNodeKindSpec = {
      ...summary,
      outputs: [
        { type: "main", id: "outputs/main/0", label: "Yes" },
        { type: "main", id: "outputs/main/1", label: "No" },
      ],
    };
    const reused: WorkflowStep = {
      ...step,
      status: "skipped",
      ...singleOutput({ kind: "inline", items }),
      reusedVersionId: earlier,
    };
    const newer: WorkflowDocument = {
      ...pinned,
      nodes: pinned.nodes.map((node) =>
        node.id === "summary" ? { ...node, kindVersion: 2, name: "New summary" } : node,
      ),
    };
    renderPanel(
      { ...output, steps: [reused] },
      {
        document: newer,
        source: { id: earlier, document: version.document },
        kinds: [twoOutputs, { ...summary, version: 2 }],
      },
    );
    expect(screen.getByText(/Reused output from Save the notes in version/u).textContent).toBe(
      "Reused output from Save the notes in version v1.",
    );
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
