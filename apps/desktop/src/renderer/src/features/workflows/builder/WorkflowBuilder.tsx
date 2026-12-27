import { refusedActWords } from "#renderer/lib/code-words.js";
import "@xyflow/react/dist/base.css";
import { ReactFlowProvider } from "@xyflow/react";
import "./WorkflowBuilder.css";
import { useEffect, useState } from "react";
import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import {
  callDaemon,
  unwrapDaemonReply,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import { useWorkflowChecks } from "../param-form/hooks/useWorkflowChecks.js";
import { useRunDocument } from "../runs/page/hooks/useRunDocument.js";
import { pinAvailability, readPinnedItems } from "../runs/page/step/pin.js";
import { ActionButton } from "../components/ActionButton.js";
import { useWorkflowCall } from "../hooks/useWorkflowCall.js";
import { useWorkflowQuery } from "../hooks/useWorkflowQuery.js";
import { useKindList } from "../hooks/useKindList.js";
import { blankWorkflow, withLayout } from "./document.js";
import { WorkflowEditor } from "./WorkflowEditor.js";
import type { BuilderLocation, EditorStart } from "./author.js";

/** Open the latest saved version and its durable draft, or the single new-workflow draft. */
export function WorkflowBuilder(
  props: BuilderLocation & { readonly loading: React.JSX.Element | null },
): React.JSX.Element | null {
  const { bridge, clock } = props.sources;
  const definitionId = props.definitionId as WorkflowDefinitionId | undefined;
  const [copy] = useState(props.copy);
  const checks = useWorkflowChecks(true);
  const catalog = useKindList(bridge);
  const pinned = useRunDocument(bridge, copy?.definitionId, copy?.workflowVersionId);
  const pinScope = useReadScope(bridge, `copy/${copy?.workflowRunId ?? ""}`);
  const initial = useWorkflowQuery(bridge, definitionId ?? "new-workflow", async (signal) => {
    const target = definitionId === undefined ? {} : { definitionId };
    const [draft, version] = await Promise.all([
      callDaemon(bridge, "workflow.draft.read", target, { signal }),
      definitionId === undefined
        ? undefined
        : callDaemon(bridge, "workflow.definition.read", { definitionId }, { signal }),
    ]);
    const saved = version === undefined ? undefined : unwrapDaemonReply(version);
    const held = unwrapDaemonReply(draft).draft;
    return { saved, held };
  });
  const [opened, setOpened] = useState<EditorStart>();
  const [choice, choose] = useState<"draft" | "saved">();
  const pin = useWorkflowCall(
    async ({ saved, step, next }: CopyRun): Promise<DaemonReply<EditorStart>> => {
      const read = await readPinnedItems(bridge, step, pinScope.openRound().signal);
      if (read.status === "refused") return read;
      const pinData = { [step.nodeId]: read.value };
      if (next.restoredVersion !== saved.versionNumber) {
        return { status: "served", value: { ...next, document: { ...next.document, pinData } } };
      }
      const reply = await callDaemon(bridge, "workflow.pinData.update", {
        definitionId: saved.id,
        nodeId: step.nodeId,
        items: read.value,
      });
      if (reply.status === "refused") return reply;
      const document = { ...saved.document, pinData: { ...saved.document.pinData, ...pinData } };
      return { status: "served", value: { ...next, saved: { ...saved, document } } };
    },
    (next) => {
      setOpened(next);
    },
  );
  const gone =
    opened === undefined &&
    ((initial.state.kind === "loaded" && initial.state.value.saved?.deletedAt !== undefined) ||
      (initial.state.kind === "failed" &&
        initial.state.refusal.code === "workflow.definition.notFound"));
  const { missing } = props;
  useEffect(() => {
    if (gone) missing();
  }, [gone, missing]);
  const { loading } = props;
  if (gone) return <LoadingNotice clock={clock} title="Loading workflows…" />;
  if (opened !== undefined)
    return (
      <ReactFlowProvider>
        <WorkflowEditor location={props} start={opened} />
      </ReactFlowProvider>
    );
  if (checks.state === "failed")
    return (
      <div role="alert">
        Couldn’t load workflow checks <TryAgainButton onPress={checks.loadAgain} />
      </div>
    );
  for (const query of [catalog, initial]) {
    if (query.state.kind === "failed")
      return (
        <CatalogFailure
          words={refusedActWords("open workflow", query.state.refusal)}
          retry={query.retry}
        />
      );
  }
  if (copy !== undefined && pinned.read.kind === "failed")
    return (
      <div role="alert">
        {refusedActWords("open this version", pinned.read.refusal)}{" "}
        <TryAgainButton onPress={pinned.readAgain} />
      </div>
    );
  if (
    checks.state !== "ready" ||
    initial.state.kind !== "loaded" ||
    catalog.state.kind !== "loaded" ||
    (copy !== undefined && pinned.read.kind !== "read")
  )
    return loading;
  const { saved, held } = initial.state.value;
  const kinds = catalog.state.value.kinds;
  const stale =
    held?.basedOnVersionNumber !== undefined && held.basedOnVersionNumber !== saved?.versionNumber;
  if (stale && choice === undefined && copy === undefined) {
    return (
      <section className="meridian-workflow-empty">
        <h2>This workflow has a newer version</h2>
        <p>
          Your draft started at version {held.basedOnVersionNumber}. The current version is{" "}
          {saved?.versionNumber}.
        </p>
        <div className="meridian-workflow-line">
          <ActionButton
            onClick={() => {
              choose("draft");
            }}
          >
            Keep draft
          </ActionButton>
          <ActionButton
            onClick={() => {
              choose("saved");
            }}
          >
            Discard draft and open saved version
          </ActionButton>
        </div>
      </section>
    );
  }
  const usingCopy = copy !== undefined && choice !== "draft" && choice !== "saved";
  const source = usingCopy && pinned.read.kind === "read" ? pinned.read : undefined;
  const draft = choice === "saved" ? undefined : held;
  const document = source?.document ?? draft?.document ?? saved?.document ?? blankWorkflow();
  const next: EditorStart = {
    saved,
    ...withLayout(document, kinds),
    kinds,
    keepDraft: choice !== undefined || usingCopy,
    restoredVersion: source?.versionNumber ?? draft?.restoredVersionNumber,
  };
  if (copy !== undefined && source !== undefined && saved !== undefined) {
    const step = copy.steps.find((step) => step.nodeId === source.document.trigger.id);
    const eligibility =
      step === undefined ? undefined : pinAvailability(source.document, step, kinds);
    const busy = pin.state.kind === "sending";
    return (
      <section className="meridian-workflow-empty">
        <h2>Copy this run into the builder?</h2>
        <p>Load version {source.versionNumber} and pin its first output as test data.</p>
        {held !== null && <p>This replaces the draft for this workflow.</p>}
        {eligibility?.kind === "refused" && <p role="alert">{eligibility.reason}</p>}
        {step === undefined && <p role="alert">This run has no output to pin.</p>}
        {pin.state.kind === "refused" && (
          <p role="alert">{refusedActWords("pin this output", pin.state.refusal)}</p>
        )}
        <div className="meridian-workflow-line">
          <ActionButton
            disabled={busy}
            onClick={() => {
              props.openRun(copy.workflowRunId);
            }}
          >
            Cancel
          </ActionButton>
          <ActionButton
            tone="primary"
            disabled={busy || eligibility?.kind !== "allowed"}
            onClick={() => {
              if (step !== undefined) pin.take({ saved, step, next });
            }}
          >
            Copy and pin
          </ActionButton>
        </div>
      </section>
    );
  }
  setOpened(next);
  return loading;
}

interface CopyRun {
  readonly saved: WorkflowDefinitionReadResponse;
  readonly step: WorkflowStep;
  readonly next: EditorStart;
}
