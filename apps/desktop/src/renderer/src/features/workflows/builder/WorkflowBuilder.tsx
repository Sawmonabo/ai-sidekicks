import { refusedActWords } from "#renderer/lib/code-words.js";
import "@xyflow/react/dist/base.css";
import "./WorkflowBuilder.css";
import { useEffect, useState } from "react";
import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { readWorkflowPayloadItems } from "#renderer/services/artifacts/workflow-payload-items.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useWorkflowChecks } from "../param-form/hooks/useWorkflowChecks.js";
import { useRunDocument } from "../runs/page/hooks/useRunDocument.js";
import { pinnedItemsOf, pinAvailability, PIN_CARRIES_FILE_REFUSAL } from "../runs/page/step/pin.js";
import { ActionButton } from "../components/ActionButton.js";
import { useWorkflowCall } from "../hooks/useWorkflowCall.js";
import type { WorkflowPinDataUpdateRequest } from "@ai-sidekicks/contracts/workflow/definition/builder";
import { useWorkflowQuery } from "../hooks/useWorkflowQuery.js";
import { useKindList } from "../hooks/useKindList.js";
import { blankWorkflow, withLayout } from "./document.js";
import { WorkflowEditor } from "./WorkflowEditor.js";
import type { BuilderLocation, EditorStart } from "./author.js";

/** Open the latest saved version and its durable draft, or the single new-workflow draft. */
export function WorkflowBuilder(props: BuilderLocation): React.JSX.Element {
  const { bridge, clock } = props.sources;
  const definitionId = props.definitionId as WorkflowDefinitionId | undefined;
  const [copy] = useState(props.copy);
  const checks = useWorkflowChecks(true);
  const catalog = useKindList(bridge);
  const pinned = useRunDocument(bridge, copy?.definitionId, copy?.workflowVersionId);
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
    const output = copy?.steps[0]?.outputRef;
    const items =
      output === undefined
        ? undefined
        : output.kind === "inline"
          ? output.items
          : unwrapDaemonReply(await readWorkflowPayloadItems(bridge, output.artifactId, signal));
    const pins = items === undefined ? undefined : pinnedItemsOf(items);
    if (items !== undefined && pins === undefined) throw PIN_CARRIES_FILE_REFUSAL;
    return { saved, held, pins };
  });
  const [opened, setOpened] = useState<EditorStart>();
  const [choice, choose] = useState<"draft" | "saved">();
  const pin = useWorkflowCall(
    ({ request }: { request: WorkflowPinDataUpdateRequest; next: EditorStart }) =>
      callDaemon(bridge, "workflow.pinData.update", request),
    (_reply, { next }) => {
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
  if (gone) return <LoadingNotice clock={clock} title="Loading workflows…" />;
  if (opened !== undefined) return <WorkflowEditor location={props} start={opened} />;
  if (checks.state === "failed")
    return (
      <div role="alert">
        Couldn’t load workflow checks <TryAgainButton onPress={checks.loadAgain} />
      </div>
    );
  for (const query of [catalog, initial]) {
    if (query.state.kind === "failed")
      return (
        <div role="alert">
          {refusedActWords("open workflow", query.state.refusal)}{" "}
          <TryAgainButton onPress={query.retry} />
        </div>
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
    return <LoadingNotice clock={clock} title="Loading workflow…" />;
  const { saved, held, pins } = initial.state.value;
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
  const step = copy?.steps[0];
  const target = choice === "saved" ? saved?.document : (held?.document ?? saved?.document);
  const document = source?.document ?? target ?? blankWorkflow();
  const prepared =
    !usingCopy || step === undefined || pins === undefined
      ? document
      : {
          ...document,
          ...(saved?.document.tags === undefined ? {} : { tags: saved.document.tags }),
          pinData: { ...saved?.document.pinData, [step.nodeId]: pins },
        };
  const next: EditorStart = {
    saved,
    document: withLayout(prepared, kinds),
    kinds,
    keepDraft: choice !== undefined || usingCopy,
    ...(source === undefined ? {} : { restoredVersion: source.versionNumber }),
  };
  if (copy !== undefined && source !== undefined && saved !== undefined) {
    const eligibility = step === undefined ? undefined : pinAvailability(source.document, step);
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
              if (pins === undefined || step === undefined) return;
              if (source.versionNumber === saved.versionNumber) {
                pin.take({
                  request: { definitionId: saved.id, nodeId: step.nodeId, items: pins },
                  next,
                });
              } else setOpened(next);
            }}
          >
            Copy and pin
          </ActionButton>
        </div>
      </section>
    );
  }
  setOpened(next);
  return <LoadingNotice clock={clock} title="Loading workflow…" />;
}
