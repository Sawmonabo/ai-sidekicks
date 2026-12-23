import { refusedActWords } from "#renderer/lib/code-words.js";
import { useEffect, useMemo, useState } from "react";
import { Dialog } from "@base-ui/react/dialog";
import { Popover } from "@base-ui/react/popover";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { workflowPinHash } from "@ai-sidekicks/contracts/workflow/definition/check";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { ActionButton } from "../components/ActionButton.js";
import { WorkflowPopover } from "../components/WorkflowPopover.js";
import { RunStatusChip } from "../components/RunStatusChip.js";
import { layoutCanvas } from "../canvas/node-box.js";
import { useWorkflowCall } from "../hooks/useWorkflowCall.js";
import { createRunRead } from "../reading.js";
import { useRunDocument } from "../runs/page/hooks/useRunDocument.js";
import { RunNow, type PartialExecution } from "../start/RunNow.js";
import { RUN_STATUS_WORDS } from "../words.js";
import { DefinitionSettings } from "./components/DefinitionSettings.js";
import { Versions } from "./components/Versions.js";
import type { BuilderLocation, EditorStart } from "./author.js";
import { useEditing } from "./hooks/useEditing.js";
import { dirtyNodes } from "./document.js";
import { WorkflowCanvas } from "./graph/WorkflowCanvas.js";
import { Inspector } from "./inspector/Inspector.js";

/** Edit an opened workflow. Runs always use a pinned version returned from the service. */
export function WorkflowEditor(props: {
  readonly location: BuilderLocation;
  readonly start: EditorStart;
}): React.JSX.Element {
  const { location, start } = props;
  const { sources, files, openRun } = location;
  const editing = useEditing(start, location);
  const { document, saved, change, unsaved, selected, save } = editing;
  const [versionOpen, setVersionOpen] = useState(location.version !== undefined);
  const [initialVersion] = useState(location.version?.versionNumber);
  const [saveOpen, setSaveOpen] = useState(false);
  const [pending, setPending] = useState<"manual" | PartialExecution>();
  const [showRun, setShowRun] = useState<"manual" | PartialExecution>(
    location.pendingRun ?? "manual",
  );
  const [runOpen, setRunOpen] = useState(location.pendingRun !== undefined);
  const summary = location.definitions.find((row) => row.id === saved?.id);
  const latest = summary?.lastRun?.workflowRunId;
  const [copied] = useState(location.copy?.workflowRunId);
  const [started, setStarted] = useState<{
    id: WorkflowRunId;
    previous: WorkflowRunId | undefined;
  }>();
  // A copied run stays on screen until we start another. Then follow the list once it catches up.
  const runId =
    started === undefined
      ? (copied ?? latest)
      : latest === undefined || latest === started.previous
        ? started.id
        : latest;
  const { state: read, read: live } = useWindowTriggeredRead(
    sources.bridge.transportReconnect,
    sources,
    runId,
    () => (runId === undefined ? undefined : createRunRead(sources, runId)),
  );
  const run = read.kind === "loaded" ? read.value : undefined;
  const { read: pinned, readAgain } = useRunDocument(
    sources.bridge,
    run?.definitionId,
    run?.workflowVersionId,
    run?.steps,
    saved,
  );
  const pins = useMemo(() => {
    const hashes = new Map<string, string>();
    for (const [id, items] of Object.entries(document.pinData ?? {})) {
      if (items === undefined) continue;
      try {
        hashes.set(id, workflowPinHash(items));
      } catch (error: unknown) {
        return { issue: error instanceof Error ? error.message : "Couldn’t compare pinned items." };
      }
    }
    return { hashes };
  }, [document.pinData]);
  const dirty = useMemo(
    () =>
      run !== undefined && pinned.kind === "read" && pins.hashes !== undefined
        ? dirtyNodes(document, run, pinned.versions, pins.hashes)
        : undefined,
    [document, run, pinned, pins],
  );
  const overlay =
    run !== undefined && pinned.kind === "read" && pins.hashes !== undefined
      ? pinned.document
      : undefined;
  const running = run?.status === "running" || run?.status === "new" || run?.status === "waiting";
  const cancel = useWorkflowCall((workflowRunId: WorkflowRunId) =>
    callDaemon(sources.bridge, "workflow.run.cancel", { workflowRunId }),
  );
  const consume = location.onConsume;
  useEffect(() => {
    consume?.();
  }, [consume]);
  useAnnounceWhenChanged(run === undefined ? undefined : RUN_STATUS_WORDS[run.status], "polite");
  function afterStart(id: string): void {
    setStarted({ id: id as WorkflowRunId, previous: latest });
    setRunOpen(false);
    location.refresh();
  }
  function startRun(execution: "manual" | PartialExecution): void {
    if (unsaved !== undefined || saved === undefined) {
      setPending(execution);
      setSaveOpen(true);
      return;
    }
    setShowRun(execution);
    setRunOpen(true);
  }
  function commit(): void {
    save(() => {
      setSaveOpen(false);
      if (pending !== undefined) {
        if (saved === undefined) location.afterCreate?.(pending);
        setShowRun(pending);
        setRunOpen(true);
      }
      setPending(undefined);
    });
  }
  const maySave = !editing.saving && editing.unfinished.size === 0 && unsaved !== undefined;
  const trigger = document.trigger;
  const inspector =
    selected === undefined || !editing.inspectorOpen ? undefined : (
      <Inspector
        key={selected.id}
        node={selected}
        editing={editing}
        kinds={start.kinds}
        run={overlay === undefined ? undefined : run}
        runDocument={overlay}
        location={location}
        stale={dirty?.has(selected.id) === true}
      />
    );
  return (
    <section
      className="meridian-workflow-editor"
      aria-label="Workflow builder"
      onKeyDown={(event) => {
        if (event.defaultPrevented || !event.currentTarget.contains(event.target as Node)) return;
        const { nodes, edges } = editing.selection;
        if (nodes.size + edges.size === 0) return;
        if (event.key === "Escape") {
          event.preventDefault();
          event.stopPropagation();
          if (editing.inspectorOpen) editing.setInspectorOpen(false);
          else editing.select([]);
          return;
        }
        if (
          (event.key === "Delete" || event.key === "Backspace") &&
          (event.target as Element).closest("input,textarea,select,[contenteditable]") === null
        ) {
          event.preventDefault();
          editing.deleteSelection();
        }
      }}
    >
      <div className="meridian-workflow-line">
        <input
          className="meridian-workflow-name"
          placeholder="Workflow name"
          aria-label="Workflow name"
          value={document.name}
          onChange={(event) => {
            change({ ...document, name: event.target.value }, undefined, "name");
          }}
        />
        <DefinitionSettings editing={editing} location={location} />
        <span className="meridian-workflow-spacer" />
        {saved !== undefined && (
          <WorkflowPopover
            label={`v${saved.versionNumber} · b3:${saved.contentHash.replace(/^b3:/u, "").slice(0, 8)}`}
            title="Versions"
            open={versionOpen}
            onOpenChange={setVersionOpen}
          >
            <Versions
              saved={saved}
              location={location}
              editing={editing}
              kinds={start.kinds}
              initialVersion={initialVersion}
              close={() => {
                setVersionOpen(false);
              }}
            />
          </WorkflowPopover>
        )}
        <WorkflowPopover
          label="Save"
          title={`Save as version ${(saved?.versionNumber ?? 0) + 1}?`}
          disabled={!maySave}
          open={saveOpen}
          onOpenChange={(open) => {
            setSaveOpen(open);
            if (!open) setPending(undefined);
          }}
        >
          <div className="meridian-workflow-line">
            <Popover.Close>Cancel</Popover.Close>
            <ActionButton tone="primary" disabled={editing.saving} onClick={commit}>
              Save
            </ActionButton>
          </div>
        </WorkflowPopover>
        {running && run !== undefined ? (
          <ActionButton
            disabled={cancel.state.kind === "sending"}
            onClick={() => {
              cancel.take(run.workflowRunId);
            }}
          >
            Cancel
          </ActionButton>
        ) : saved !== undefined && unsaved === undefined && editing.issues.length === 0 ? (
          <RunNow
            bridge={sources.bridge}
            definitionId={saved.id}
            saved={saved}
            onStarted={afterStart}
            open={runOpen}
            onOpenChange={(open) => {
              setRunOpen(open);
              if (!open) setShowRun("manual");
            }}
            {...(showRun === "manual" ? {} : { execution: showRun })}
          />
        ) : (
          <ActionButton
            tone="primary"
            disabled={!maySave}
            onClick={() => {
              startRun("manual");
            }}
          >
            Run now
          </ActionButton>
        )}
      </div>
      <div className="meridian-workflow-line">
        <ActionButton disabled={editing.undo === undefined} onClick={editing.undo}>
          Undo
        </ActionButton>
        <ActionButton disabled={editing.redo === undefined} onClick={editing.redo}>
          Redo
        </ActionButton>
        <ActionButton
          onClick={() => {
            const layout = layoutCanvas(
              document,
              start.kinds,
              Object.entries(editing.graph.nodeHandles),
            );
            change(
              { ...document, layout: { ...document.layout, nodes: layout.nodes } },
              "Tidied the canvas",
            );
          }}
        >
          Tidy up
        </ActionButton>
        <ActionButton
          disabled={saved === undefined || files.busy}
          onClick={() => {
            if (saved !== undefined)
              files.exportWorkflow(saved.id, saved.name, saved.versionNumber);
          }}
        >
          Export…
        </ActionButton>
        <ActionButton disabled={files.busy} onClick={files.importWorkflow}>
          Import…
        </ActionButton>
        <ActionButton
          disabled={saved === undefined}
          onClick={() => {
            location.frameStore.navigate({ kind: "workflows", tab: "builder" });
          }}
        >
          New workflow
        </ActionButton>
        <span className="meridian-workflow-spacer" />
        {run !== undefined && (
          <>
            <RunStatusChip status={run.status} />
            <ActionButton
              onClick={() => {
                openRun(run.workflowRunId);
              }}
            >
              Open run
            </ActionButton>
          </>
        )}
        {read.kind === "failed" && (
          <ActionButton
            onClick={() => {
              live?.refresh("user-request");
            }}
          >
            {refusedActWords("load this run", read.refusal)} · Try again
          </ActionButton>
        )}
        {pinned.kind === "failed" && (
          <ActionButton onClick={readAgain}>
            {refusedActWords("load the version this run used", pinned.refusal)} · Try again
          </ActionButton>
        )}
      </div>
      <div className="meridian-workflow-workspace" inert={editing.saving}>
        <WorkflowCanvas
          kinds={start.kinds}
          editing={editing}
          run={run}
          runDocument={overlay}
          dirty={dirty}
          sources={sources}
          startRun={
            running || editing.unfinished.size > 0 || editing.issues.length > 0
              ? undefined
              : startRun
          }
          askSave={
            maySave
              ? () => {
                  setSaveOpen(true);
                }
              : undefined
          }
        />
        {inspector}
      </div>
      <footer className="meridian-workflow-validation">
        {unsaved !== undefined && <span>{unsaved}</span>}
        {editing.unfinished.size > 0 && (
          <ActionButton onClick={editing.discardInputs}>Discard incomplete edits</ActionButton>
        )}
        {editing.failure !== undefined && <strong role="alert">{editing.failure}</strong>}
        {pins.issue !== undefined && <strong role="alert">{pins.issue}</strong>}
        {cancel.state.kind === "refused" && (
          <strong role="alert">{refusedActWords("cancel this run", cancel.state.refusal)}</strong>
        )}
        {saved?.packageWarnings.map((warning) => (
          <small key={warning.nodeId}>{warning.detail}</small>
        ))}
        {trigger === undefined && document.nodes.length === 0
          ? null
          : editing.issues.map((issue, index) => <span key={index}>{issue}</span>)}
      </footer>
      {editing.leave !== undefined && (
        <Dialog.Root
          open
          onOpenChange={(open) => {
            if (!open) editing.leave?.(false);
          }}
        >
          <OverlayDialogPopup
            className="meridian-workflow-dialog"
            backdropClassName="meridian-workflow-backdrop"
          >
            <Dialog.Title>Leave the builder?</Dialog.Title>
            <Dialog.Description>{unsaved}</Dialog.Description>
            <div className="meridian-workflow-line">
              <Dialog.Close>Stay</Dialog.Close>
              <ActionButton
                onClick={() => {
                  editing.leave?.(true);
                }}
              >
                {editing.unfinished.size > 0
                  ? "Leave without incomplete edits"
                  : "Leave with draft"}
              </ActionButton>
              <ActionButton
                tone="primary"
                disabled={!maySave}
                onClick={() => {
                  save(() => {
                    editing.leave?.(true);
                  });
                }}
              >
                Save
              </ActionButton>
            </div>
          </OverlayDialogPopup>
        </Dialog.Root>
      )}
    </section>
  );
}
