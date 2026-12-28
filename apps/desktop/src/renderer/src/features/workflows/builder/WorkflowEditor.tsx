import { useDraftProviderFailure } from "#renderer/store/providers/hooks/useProviderSections.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { useContext, useEffect, useMemo, useRef, useState } from "react";
import { WorkflowServiceReadyContext } from "../service-ready.js";
import { Dialog } from "@base-ui/react/dialog";
import { Popover } from "@base-ui/react/popover";
import { useViewport } from "@xyflow/react";
import type { WorkflowVersionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import { WORKFLOW_RUN_NOT_FOUND_CODE } from "@ai-sidekicks/contracts/workflow/run/failures";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { workflowPinHash } from "@ai-sidekicks/contracts/workflow/definition/check";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { formatPercent } from "#renderer/lib/wire/figures.js";
import { ScreenBack } from "#renderer/components/ScreenBack/ScreenBack.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { isScreenBehindList } from "#renderer/store/window/store.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { GlyphName } from "#renderer/styles/glyphs.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { RunProgressControl } from "../components/RunControl.js";
import { WorkflowCommandsVisibleContext } from "../command-target.js";
import { builderRunControl } from "../runs/controls.js";
import { currentStep } from "../runs/steps.js";
import { RunReadFailure } from "../components/RunReadFailure.js";
import { ActionButton, actionButtonClasses } from "../components/ActionButton.js";
import { WorkflowPopover } from "../components/WorkflowPopover.js";
import { RunStatusChip } from "../components/RunStatusChip.js";
import { layoutCanvas } from "../canvas/node-box.js";
import { useRunRead } from "../hooks/useRunRead.js";
import { useRunDocument } from "../runs/page/hooks/useRunDocument.js";
import { PackageWarnings, PACKAGES_NOT_LOCKED } from "../components/PackageWarnings.js";
import { NodeLink } from "../components/NodeLink.js";
import { WorkflowRefusal } from "../components/WorkflowRefusal.js";
import { useWorkflowStart, type PartialExecution } from "../hooks/useWorkflowStart.js";
import { RunNow } from "../start/RunNow.js";
import { RUN_STATUS_WORDS } from "../words.js";
import { DefinitionSettings } from "./components/DefinitionSettings.js";
import { useVersions } from "./versions/useVersions.js";
import { Versions } from "./components/Versions.js";
import type { BuilderLocation, BuilderReading, EditorStart } from "./author.js";
import { useEditing, type WorkflowEditing } from "./hooks/useEditing.js";
import { workflowNodes } from "../canvas/nodes.js";
import { dirtyNodes, type WorkflowIssue } from "./document.js";
import { fieldIssues } from "./fields.js";
import { WorkflowCanvas } from "./graph/WorkflowCanvas.js";
import { Inspector } from "./inspector/Inspector.js";
import { workflowChoices } from "./parameters.js";

/** Edit an opened workflow. Runs always use a pinned version returned from the service. */
export function WorkflowEditor(props: {
  readonly location: BuilderLocation;
  readonly start: EditorStart;
  readonly reading: BuilderReading;
}): React.JSX.Element {
  const { location, start } = props;
  const folded = useWindowStore(location.frameStore, (state) => state.isFrameFolded);
  const behindList = useWindowStore(location.frameStore, isScreenBehindList);
  const { sources, files, openRun } = location;
  const hasServiceAnswered = useContext(WorkflowServiceReadyContext);
  const { exportWorkflow } = files;
  const locale = useClockLocale();
  const editing = useEditing(start, location, props.reading);
  const { document, saved, change, unsaved, selected, save, canSave } = editing;
  const versions = useVersions(location, saved, start.kinds);
  const versionButton = useRef<HTMLButtonElement>(null);
  const wasOpen = useRef(versions.open);
  useEffect(() => {
    if (!versions.open && wasOpen.current) versionButton.current?.focus();
    wasOpen.current = versions.open;
  }, [versions.open]);
  const closeVersions = versions.close;
  const comparing = versions.comparison !== undefined;
  const [saveDialog, setSaveDialog] = useState<"save" | "retryPackages">();
  const [pending, setPending] = useState<"manual" | PartialExecution>();
  // A version recovered after disconnect supersedes its question, never replaying a run.
  useEffect(() => {
    setSaveDialog(undefined);
    setPending(undefined);
  }, [saved?.workflowVersionId]);
  const created = useRef(location.pendingRun);
  const summary = location.definitions?.find((row) => row.id === saved?.id);
  const kinds = useMemo(
    () => workflowChoices(start.kinds, location.definitions),
    [start.kinds, location.definitions],
  );
  const latest = summary?.lastRun?.workflowRunId;
  // Another trigger may fire while this window is controlling the run it started.
  const [selectedRun, setSelectedRun] = useState(location.copy?.workflowRunId);
  const runId = selectedRun ?? latest;
  const { state: read, retry: readRunAgain } = useRunRead(
    sources,
    hasServiceAnswered ? runId : undefined,
  );
  const run = read.kind === "loaded" ? read.value : undefined;
  const deleted = read.kind === "failed" && read.refusal.code === WORKFLOW_RUN_NOT_FOUND_CODE;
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
  const overlay = useMemo(
    () =>
      run !== undefined && pinned.kind === "read" && pins.hashes !== undefined
        ? {
            run,
            document: pinned.document,
            dirty: dirtyNodes(document, run, pinned.versions, pins.hashes),
          }
        : undefined,
    [document, run, pinned, pins],
  );
  const { fields, fieldSample } = editing;
  const notes = useMemo(
    () => (comparing ? [] : fieldIssues({ document, fields }, start.kinds, overlay, fieldSample)),
    [comparing, document, fields, start.kinds, overlay, fieldSample],
  );
  const control = run === undefined ? undefined : builderRunControl(run);
  const trigger = document.trigger;
  const hasCanvasContent =
    trigger !== undefined || document.nodes.length > 0 || (document.layout?.notes?.length ?? 0) > 0;
  const repositoryParam = trigger && editing.graph.nodeHandles[trigger.id]?.repositoryParam;
  const launchRun = useWorkflowStart(sources.bridge, afterStart, openRun);
  const { panel, setPanel } = launchRun;
  const starting = launchRun.state.kind === "sending";
  const hasPackageWarnings = saved !== undefined && saved.packageWarnings.length > 0;
  // Opening an existing version stands. A save can fail to lock packages again in a new version.
  useAnnounceWhenChanged(hasPackageWarnings ? PACKAGES_NOT_LOCKED : null, "assertive", {
    isReadSettlement: true,
    attempt: saved?.workflowVersionId,
    isStanding: comparing,
  });
  const providerFailure = useDraftProviderFailure();
  const runnable =
    hasServiceAnswered &&
    trigger !== undefined &&
    !starting &&
    (selectedRun === undefined || run !== undefined || deleted) &&
    !editing.saving &&
    editing.unfinished.size === 0 &&
    editing.issues.length === 0 &&
    (unsaved !== undefined || !hasPackageWarnings);
  useAnnounceWhenChanged(
    run === undefined ? undefined : `Run ${RUN_STATUS_WORDS[run.status].toLowerCase()}`,
    "polite",
  );
  function afterStart(id: WorkflowRunId): void {
    setSelectedRun(id);
    location.refresh();
  }
  function launch(
    execution: "manual" | PartialExecution,
    workflowVersionId: WorkflowVersionId,
  ): void {
    if (trigger === undefined) return;
    if (execution !== "manual" && repositoryParam !== undefined && !trigger.inputs?.length) {
      launchRun.take({ definition: { workflowVersionId, name: document.name }, execution });
      return;
    }
    setPanel(execution);
  }
  // Creating a workflow replaces the builder route. Consume its one pending action on that version.
  const openCreated = useLatestRef(() => {
    const request = created.current;
    if (request === undefined) return;
    created.current = undefined;
    const { route, routeWriteCount } = location.frameStore.getState();
    if (
      request.routeWriteCount !== routeWriteCount ||
      route.kind !== "workflows" ||
      route.tab !== "builder" ||
      route.definitionId !== location.definitionId
    )
      return;
    if (saved?.workflowVersionId !== request.workflowVersionId || unsaved !== undefined) {
      editing.report("The workflow changed after saving. Review it before starting a run.");
    } else if (!hasPackageWarnings) {
      launch(request.execution, saved.workflowVersionId);
    }
  });
  const consume = location.onConsume;
  useEffect(() => {
    openCreated.current();
    consume?.();
  }, [consume, openCreated]);
  function startRun(execution: "manual" | PartialExecution): void {
    if (unsaved !== undefined || saved === undefined) {
      setPending(execution);
      setSaveDialog("save");
      return;
    }
    launch(execution, saved.workflowVersionId);
  }
  function commit(): void {
    save((version) => {
      setSaveDialog(undefined);
      setPending(undefined);
      if (pending === undefined || version.packageWarnings.length > 0) return;
      if (saved === undefined) {
        location.afterCreate?.({
          routeWriteCount: location.frameStore.getState().routeWriteCount,
          workflowVersionId: version.workflowVersionId,
          execution: pending,
        });
      } else {
        launch(pending, version.workflowVersionId);
      }
    });
  }
  function saveButton(mode: "save" | "retryPackages"): React.JSX.Element {
    const retry = mode === "retryPackages";
    const enabled = retry ? editing.canRetryPackages : canSave;
    return (
      <WorkflowPopover
        label={retry ? "Retry package lock" : "Save"}
        primary={!retry}
        className={retry ? undefined : "meridian-workflow-save"}
        title={
          retry
            ? "Retry locking packages and save a version if the locks change?"
            : `Save as version ${(saved?.versionNumber ?? 0) + 1}?`
        }
        disabled={!enabled}
        open={saveDialog === mode}
        onOpenChange={(open) => {
          if (editing.saving) return;
          setSaveDialog(open ? mode : undefined);
          if (!open) setPending(undefined);
        }}
      >
        {saveDialog === mode && !editing.leave && (
          <StandingContent>
            {failures}
            <ValidationIssues editing={editing} />
          </StandingContent>
        )}
        <div className="meridian-workflow-line">
          <Popover.Close disabled={editing.saving}>Cancel</Popover.Close>
          <ActionButton tone="primary" disabled={!enabled} onClick={commit}>
            {retry ? "Retry" : "Save"}
          </ActionButton>
        </div>
      </WorkflowPopover>
    );
  }
  const failures = (
    <>
      {providerFailure && <InlineRefusal isQuiet {...providerFailure} />}
      {editing.failure !== undefined && (
        <strong>
          <AnnouncedLine
            element="span"
            politeness="assertive"
            words={editing.failure.words}
            attempt={editing.failure}
          />
        </strong>
      )}
      {editing.draftFailure !== undefined && (
        <strong>
          <AnnouncedLine
            element="span"
            politeness="assertive"
            words={editing.draftFailure.words}
            attempt={editing.draftFailure}
          />
        </strong>
      )}
    </>
  );
  const inspector =
    selected === undefined || !editing.inspectorOpen ? undefined : (
      <Inspector
        key={selected.id}
        node={selected}
        editing={editing}
        summary={summary}
        locale={locale}
        kinds={kinds}
        run={overlay?.run}
        runDocument={overlay?.document}
        location={location}
        stale={overlay?.dirty.has(selected.id) === true}
      />
    );
  const showStep = folded && inspector !== undefined && !versions.open;
  const toolbarInert = !hasServiceAnswered || editing.saving || showStep;
  return (
    <section
      className="meridian-workflow-editor"
      data-folded={folded || undefined}
      data-workflow-step-level={showStep || undefined}
      aria-label="Workflow builder"
      onKeyDown={(event) => {
        if (event.defaultPrevented || !event.currentTarget.contains(event.target as Node)) return;
        if (versions.open && event.key === "Escape") {
          event.preventDefault();
          event.stopPropagation();
          if (!editing.saving) closeVersions();
          return;
        }
        if (comparing) return;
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
          !isEditableTarget(event.target)
        ) {
          event.preventDefault();
          editing.deleteSelection();
        }
      }}
    >
      {showStep && (
        <ScreenBack
          label={document.name || "Workflow"}
          accessibleName={`Back to ${document.name || "workflow"}`}
          disabled={editing.saving}
          onBack={() => editing.setInspectorOpen(false)}
        />
      )}
      <div className="meridian-workflow-line meridian-workflow-toolbar" inert={toolbarInert}>
        <input
          className="meridian-workflow-name"
          placeholder="Workflow name"
          aria-label="Workflow name"
          readOnly={comparing}
          value={versions.comparison?.document.name ?? document.name}
          onChange={(event) => {
            change({ ...document, name: event.target.value }, undefined, "name");
          }}
        />
        {!comparing && saveButton("save")}
        {panel === undefined && control !== undefined && run !== undefined ? (
          <RunProgressControl
            key={`${run.workflowRunId}/${control}`}
            action={control}
            run={run}
            bridge={sources.bridge}
          />
        ) : comparing ? null : saved !== undefined &&
          (panel !== undefined || (unsaved === undefined && editing.issues.length === 0)) ? (
          <RunNow
            bridge={sources.bridge}
            definitionId={saved.id}
            saved={saved}
            repositoryParam={repositoryParam}
            start={launchRun}
            disabled={!runnable || unsaved !== undefined || control !== undefined}
            previousRunId={run === undefined ? undefined : latest}
          />
        ) : (
          <ActionButton
            disabled={!canSave || !runnable}
            onClick={() => {
              startRun("manual");
            }}
          >
            <Glyph name="play" />
            Run now
          </ActionButton>
        )}
        {!comparing && (
          <DefinitionSettings
            editing={editing}
            location={location}
            summary={summary}
            locale={locale}
          />
        )}
        <HoverLabel
          text={
            saved === undefined
              ? "Versions"
              : `Versions · b3:${saved.contentHash.replace(/^b3:/u, "").slice(0, 8)}`
          }
          textRole="description"
          side="bottom"
        >
          <button
            ref={versionButton}
            type="button"
            className={actionButtonClasses("outline", "meridian-workflow-setting")}
            aria-expanded={versions.open}
            aria-label={saved === undefined ? "Versions" : `Versions · v${saved.versionNumber}`}
            onClick={versions.open ? closeVersions : versions.show}
          >
            <Glyph name="worktree" />
            {saved === undefined ? "Versions" : `v${saved.versionNumber}`}
          </button>
        </HoverLabel>
        {comparing ? (
          <span>{versions.caption}</span>
        ) : (
          <>
            <div className="meridian-workflow-tools">
              <ToolbarAction
                label="Tidy up"
                glyph="grid"
                act={() => {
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
              />
              {exportWorkflow && (
                <ToolbarAction
                  label="Export…"
                  glyph="arrow-up"
                  act={
                    saved === undefined || files.busy
                      ? undefined
                      : () => exportWorkflow(saved.id, saved.name, saved.versionNumber)
                  }
                />
              )}
              {files.importWorkflow && (
                <ToolbarAction
                  label="Import…"
                  glyph="arrow-up"
                  inverted
                  act={files.busy ? undefined : files.importWorkflow}
                />
              )}
            </div>
            <div className="meridian-workflow-tools">
              <ToolbarAction label="Undo" glyph="undo" act={editing.undo} />
              <ToolbarAction label="Redo" glyph="redo" act={editing.redo} />
            </div>
          </>
        )}
        <span className="meridian-workflow-spacer" />
        {run !== undefined && (
          <>
            <RunStatusChip status={run.status} waitCause={currentStep(run)?.waitCause} />
            <ActionButton
              onClick={() => {
                openRun(run.workflowRunId);
              }}
            >
              Open run
            </ActionButton>
          </>
        )}
        {deleted ? (
          <AnnouncedLine
            element="span"
            words="The previous run has been deleted."
            politeness="polite"
          />
        ) : (
          read.kind === "failed" && <RunReadFailure state={read} retry={readRunAgain} />
        )}
        {pinned.kind === "failed" && (
          <ActionButton onClick={readAgain}>
            {refusedActWords("load the version this run used", pinned.refusal)} · Try again
          </ActionButton>
        )}
        <ToolbarAction
          label="New workflow"
          glyph="plus"
          act={
            saved === undefined
              ? undefined
              : () => location.frameStore.navigate({ kind: "workflows", tab: "builder" })
          }
        />
        <ZoomReadout />
      </div>
      <div className="meridian-workflow-workspace" inert={editing.saving}>
        <div className="meridian-workflow-drawing-level" inert={showStep}>
          <WorkflowCommandsVisibleContext value={!behindList && !toolbarInert}>
            <WorkflowCanvas
              key={versions.comparison?.source.workflowVersionId ?? "draft"}
              comparison={versions.comparison}
              kinds={kinds}
              editing={editing}
              run={comparing ? undefined : overlay?.run}
              runDocument={comparing ? undefined : overlay?.document}
              dirty={comparing ? undefined : overlay?.dirty}
              startRun={
                control !== undefined || !runnable || panel !== undefined ? undefined : startRun
              }
              askSave={
                canSave
                  ? () => {
                      setSaveDialog("save");
                    }
                  : undefined
              }
            />
          </WorkflowCommandsVisibleContext>
        </div>
        {!comparing && inspector}
        {versions.open && (
          <Versions
            location={location}
            editing={editing}
            versions={versions}
            close={closeVersions}
            kinds={kinds}
          />
        )}
      </div>
      {!comparing && (
        <footer className="meridian-workflow-validation">
          {editing.connectionRefusal !== undefined && (
            <strong>
              <AnnouncedLine
                element="span"
                words={editing.connectionRefusal}
                politeness="assertive"
              />
            </strong>
          )}
          {unsaved !== undefined && <span>{unsaved}</span>}
          {editing.unfinished.size > 0 && (
            <ActionButton onClick={editing.discardInputs}>Discard incomplete edits</ActionButton>
          )}
          {editing.leave === undefined && saveDialog === undefined && (
            <StandingContent>{failures}</StandingContent>
          )}
          {pins.issue !== undefined && (
            <strong>
              <AnnouncedLine element="span" words={pins.issue} politeness="assertive" />
            </strong>
          )}
          {panel === undefined && launchRun.state.kind === "refused" && (
            <WorkflowRefusal
              action="start this run"
              refusal={launchRun.state.refusal}
              nodes={workflowNodes(document)}
            />
          )}
          {saved !== undefined && hasPackageWarnings && (
            <>
              <PackageWarnings definition={saved} nodes={document.nodes} select={editing.select} />
              {unsaved === undefined && saveButton("retryPackages")}
            </>
          )}
          {editing.leave === undefined && saveDialog === undefined && hasCanvasContent && (
            <ValidationIssues editing={editing} notes={notes} />
          )}
        </footer>
      )}
      {editing.leave !== undefined && (
        <Dialog.Root
          open
          onOpenChange={(open) => {
            if (!open && !editing.saving) editing.leave?.("stay");
          }}
        >
          <OverlayDialogPopup
            aboveBootCover
            className="meridian-workflow-dialog"
            backdropClassName="meridian-workflow-backdrop"
          >
            <Dialog.Title>Leave the builder?</Dialog.Title>
            <Dialog.Description>{unsaved}</Dialog.Description>
            <StandingContent>{failures}</StandingContent>
            <ValidationIssues editing={editing} />
            <div className="meridian-workflow-line">
              <Dialog.Close disabled={editing.saving}>Stay</Dialog.Close>
              <ActionButton
                disabled={editing.saving || !hasServiceAnswered}
                onClick={() => {
                  editing.leave?.("draft");
                }}
              >
                {editing.unfinished.size > 0
                  ? "Leave without incomplete edits"
                  : "Leave with draft"}
              </ActionButton>
              <ActionButton
                tone="primary"
                disabled={!canSave}
                onClick={() => {
                  save();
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

function ToolbarAction(props: {
  readonly label: string;
  readonly glyph: GlyphName;
  readonly inverted?: boolean;
  readonly act: (() => void) | undefined;
}): React.JSX.Element {
  return (
    <HoverLabel text={props.label} textRole="name" side="bottom">
      <ActionButton
        className="meridian-workflow-tool"
        data-inverted={props.inverted}
        disabled={props.act === undefined}
        focusableWhenDisabled
        onClick={props.act}
      >
        <Glyph name={props.glyph} />
      </ActionButton>
    </HoverLabel>
  );
}

function ZoomReadout(): React.JSX.Element {
  const { zoom } = useViewport();
  return <span className="meridian-workflow-zoom">{formatPercent(zoom)}</span>;
}

function ValidationIssues({
  editing,
  notes = [],
}: {
  readonly editing: WorkflowEditing;
  readonly notes?: readonly WorkflowIssue[];
}): React.JSX.Element {
  const nodes = new Map(workflowNodes(editing.document).map((node) => [node.id, node]));
  function select(ids: readonly string[]): void {
    editing.leave?.("stay");
    editing.select(ids);
  }
  return (
    <>
      {[...editing.issues, ...notes].map(({ nodeIds, message }, index) => (
        <span key={index}>
          {nodeIds.map((id) => {
            const node = nodes.get(id);
            if (node === undefined) return null;
            return (
              <span key={id}>
                <NodeLink node={node} select={select} />
                {" · "}
              </span>
            );
          })}
          {message}
        </span>
      ))}
    </>
  );
}
