import type { LeaveDecision } from "#renderer/routing/leave-guard.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { useDraftProviderFailure } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { FieldSample } from "../fields.js";
import { clearMissingAgents } from "../agents.js";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import { attachedToolIds, workflowNodes } from "../../canvas/nodes.js";
import { kindOf } from "../../canvas/kinds.js";
import { agentDefinitionFeedFor } from "#renderer/services/daemon/definitions.js";
import { useToolInventory } from "#renderer/services/daemon/hooks/useToolInventory.js";
import {
  useCallbackTools,
  type CallbackToolReading,
} from "#renderer/services/daemon/hooks/useCallbackTools.js";
import {
  useAgentDefinitions,
  type AgentDefinitionReading,
} from "#renderer/store/agents/hooks/useAgentDefinitions.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { WorkflowServiceReadyContext } from "../../service-ready.js";
import type { WorkflowDraftUpdateRequest } from "@ai-sidekicks/contracts/workflow/definition/builder";
import type {
  WorkflowDraftDocument,
  WorkflowNodeId,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowPinnedItem } from "@ai-sidekicks/contracts/workflow/definition/item";
import type {
  WorkflowDefinitionCreateResponse,
  WorkflowDefinitionReadResponse,
  WorkflowDefinitionUpdateRequest,
  WorkflowDefinitionUpdateResponse,
} from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowVersionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/versions";
import type { WorkflowGraphCheckInput } from "@ai-sidekicks/contracts/workflow/definition/refusals";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { Announce } from "#renderer/components/LiveAnnouncer/announcer.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { PACKAGES_NOT_LOCKED } from "../../components/PackageWarnings.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { answerLost, callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { BuilderLocation, BuilderReading, EditorStart } from "../author.js";
import { matchingUpdate, type UnansweredUpdate } from "../recovery.js";
import { useVersionList } from "../versions/useVersions.js";
import {
  bindReferences,
  blankWorkflow,
  findingIssue,
  graphInput,
  removeSelection,
  unsavedWords,
  validationIssues,
  withLayout,
  WorkflowHandles,
  type WorkflowIssue,
} from "../document.js";
import { canPinNode } from "../../runs/page/step/pin.js";
import { interruptedWrite, WorkflowDraftWriter } from "../drafts.js";

/** Document, selection and typed edits shared by the canvas, toolbar and inspector. */
export interface WorkflowEditing {
  readonly document: WorkflowDraftDocument;
  readonly registry: AgentDefinitionReading;
  readonly callbackTools: CallbackToolReading;
  readonly toolInventory: Omit<ReturnType<typeof useToolInventory>, "read">;
  readonly agents: ReadonlyMap<string, AgentDefinitionListEntry> | undefined;
  readonly saved: WorkflowDefinitionReadResponse | undefined;
  readonly selection: Selection;
  readonly selected: WorkflowTriggerNode | undefined;
  readonly inspectorOpen: boolean;
  readonly setInspectorOpen: (open: boolean) => void;
  readonly isSelectionToolOnly: boolean;
  readonly graph: WorkflowGraphCheckInput;
  readonly issues: readonly WorkflowIssue[];
  readonly fields: EditorStart["fields"];
  readonly fieldSample: FieldSample | undefined;
  readonly setFieldSample: (sample: FieldSample | undefined) => void;
  readonly connectionRefusal: string | undefined;
  readonly showConnectionRefusal: (reason: string | undefined) => void;
  readonly failure: { readonly words: string } | undefined;
  readonly draftFailure: { readonly words: string } | undefined;
  readonly unsaved: string | undefined;
  readonly saving: boolean;
  readonly unfinished: ReadonlyMap<string, string>;
  readonly holdInput: (key: string, value: string | undefined, expected?: string) => void;
  readonly discardInputs: () => void;
  readonly flush: () => Promise<boolean>;
  readonly leave: ResolveLeave | undefined;
  readonly select: (ids: readonly string[]) => void;
  readonly updateSelection: (part: keyof Selection, changes: readonly SelectionChange[]) => void;
  readonly deleteSelection: () => void;
  readonly disconnect: (edgeId: string) => void;
  readonly change: (
    document: WorkflowDraftDocument,
    announcement?: string,
    coalesce?: string,
  ) => void;
  readonly tagsChanged: (tags: string[]) => void;
  readonly pin: (nodeId: WorkflowNodeId, items: WorkflowPinnedItem[] | null) => Promise<boolean>;
  readonly setting: (patch: Partial<WorkflowDefinitionReadResponse>) => void;
  readonly report: (detail: string | undefined) => void;
  readonly undo: (() => void) | undefined;
  readonly redo: (() => void) | undefined;
  readonly canSave: boolean;
  readonly canRestore: (version: WorkflowVersionReadResponse) => boolean;
  readonly canRetryPackages: boolean;
  readonly save: (then?: (version: SavedVersion) => void) => void;
  readonly restore: (version: WorkflowVersionReadResponse) => Promise<string | undefined>;
}
type ResolveLeave = (choice: "stay" | "draft" | "saved", promote?: () => void) => void;

type SavedVersion = Pick<WorkflowDefinitionUpdateResponse, "workflowVersionId" | "packageWarnings">;

interface Selection {
  readonly nodes: ReadonlySet<string>;
  readonly edges: ReadonlySet<string>;
}

interface SelectionChange {
  readonly id: string;
  readonly selected: boolean;
}

interface Revision extends Pick<EditorStart, "document" | "fields" | "restoredVersion"> {
  readonly group?: string | undefined;
}
interface History {
  readonly past: Revision[];
  readonly current: Revision;
  readonly future: Revision[];
}

const HISTORY_LIMIT = 200;
const MISSING_AGENT = { words: "A sidekick was removed. Review the affected steps before saving." };

/** Keep local editing atomic and serialize draft writes ahead of a version commit. */
export function useEditing(
  start: EditorStart,
  location: BuilderLocation,
  reading: BuilderReading,
): WorkflowEditing {
  const {
    sources: { bridge, clock },
    frameStore,
    definitionId,
  } = location;
  const hasServiceAnswered = useContext(WorkflowServiceReadyContext);
  const service = useReadScope(bridge, hasServiceAnswered ? "builder" : undefined);
  const ready = useLatestRef(hasServiceAnswered);
  const canContinue = () => ready.current && !service.isAbandoned;
  const announce = useAnnounce();
  const owner = useOwnerWindow();
  const [initial] = useState<Revision>(() => ({
    document: localDraft(start.document, start.saved),
    fields: start.fields,
    restoredVersion: start.restoredVersion,
  }));
  const [history, setHistory] = useState<History>(() => ({
    past: [],
    current: initial,
    future: [],
  }));
  const { past, current, future } = history;
  const usesAgent = (body: WorkflowDraftDocument) =>
    body.nodes.some((node) => kindOf(start.kinds, node)?.category === "agent");
  const hasAgent = usesAgent(current.document);
  const registry = useAgentDefinitions(
    agentDefinitionFeedFor(bridge),
    hasServiceAnswered && hasAgent,
  );
  const toolInventory = useToolInventory(
    location.sources,
    hasServiceAnswered &&
      workflowNodes(current.document).some((node) =>
        kindOf(start.kinds, node)?.params.some((field) => field.type === "mcpTool"),
      ),
  );
  const callbackTools = useCallbackTools(
    bridge,
    clock,
    hasServiceAnswered &&
      current.document.nodes.some((node) =>
        kindOf(start.kinds, node)?.params.some((field) => field.type === "callbackTool"),
      ),
  );
  const catalog = callbackTools.state.kind === "loaded" ? callbackTools.state.value : undefined;
  const agents = useMemo(
    () =>
      registry.state.status === "served"
        ? new Map<string, AgentDefinitionListEntry>(
            registry.state.definitions
              .filter((row) => !row.orphaned)
              .map((row) => [row.definitionId, row]),
          )
        : undefined,
    [registry.state],
  );
  const { document: draft, issues: agentIssues } = useMemo(
    () =>
      agents === undefined
        ? { document: current.document, issues: [] }
        : clearMissingAgents(current.document, start.kinds, agents),
    [current.document, start.kinds, agents],
  );
  const missingAgent = current.document !== draft;
  const [selection, setSelection] = useState<Selection>(() => ({
    nodes: new Set(),
    edges: new Set(),
  }));
  const [fieldSample, setFieldSample] = useState<FieldSample>();
  const [inspectorOpen, setInspectorOpen] = useState(false);
  const [saved, setSaved] = useState(start.saved);
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<WorkflowEditing["failure"]>();
  const report = useCallback((words: string | undefined) => {
    setFailure(words === undefined ? undefined : { words });
  }, []);
  const [saveIssues, setSaveIssues] = useState<WorkflowIssue[]>([]);
  const [connectionRefusal, showConnectionRefusal] = useState<string>();
  const [leave, setLeave] = useState<ResolveLeave>();
  const [unfinished, setUnfinished] = useState<ReadonlyMap<string, string>>(new Map());
  const [draftFailure, setDraftFailure] = useState<WorkflowEditing["draftFailure"]>();
  const writer = useMemo(
    () =>
      new WorkflowDraftWriter(
        bridge,
        clock,
        start.held,
        () => ready.current,
        (words, explicit) => {
          setDraftFailure((previous) => {
            if (words === undefined) return undefined;
            return !explicit && previous?.words === words ? previous : { words };
          });
        },
      ),
    [bridge, clock, start.held, ready],
  );
  const promoted = useRef<string | undefined>(undefined);
  const handles = useMemo(() => new WorkflowHandles(), []);
  const graph = useMemo(
    () => graphInput(draft, start.kinds, handles),
    [draft, start.kinds, handles],
  );
  const document = useMemo(() => {
    const tags = saved?.document.tags;
    const tagged = tags === undefined ? draft : { ...draft, tags };
    if (saved?.document.pinData === undefined && draft.pinData === undefined) return tagged;
    const pins = { ...saved?.document.pinData, ...draft.pinData };
    return {
      ...tagged,
      pinData: Object.fromEntries(
        Object.entries(pins).filter(([id]) => graph.nodeHandles[id]?.canPin),
      ),
    };
  }, [draft, saved, graph]);
  const selected =
    selection.nodes.size === 1 && selection.edges.size === 0
      ? workflowNodes(document).find((node) => selection.nodes.has(node.id))
      : undefined;
  const attached = useMemo(
    () => attachedToolIds(graph.trigger?.id, graph.edges),
    [graph.trigger?.id, graph.edges],
  );
  const ports = selected === undefined ? undefined : graph.nodeHandles[selected.id];
  // A tool with no inputs cannot be run even before it is connected.
  const isSelectionToolOnly =
    selected !== undefined &&
    (attached.has(selected.id) ||
      (ports?.inputs.length === 0 && ports.outputs.some((output) => output.type === "tool")));
  const issues = useMemo(
    () => [...validationIssues(graph, document, start.kinds, catalog), ...agentIssues],
    [graph, document, start.kinds, catalog, agentIssues],
  );
  const changes = useMemo(
    () =>
      unsavedWords(document, saved?.document ?? blankWorkflow(), saved?.versionNumber) ??
      (Object.keys(draft.pinData ?? {}).length > 0 ? "Unsaved test data." : undefined),
    [document, draft, saved],
  );
  const unsaved =
    unfinished.size > 0 ? "Finish editing the incomplete fields before saving." : changes;
  const edit = useMemo(() => ({ current, unfinished }), [current, unfinished]);
  const [unanswered, setUnanswered] = useState<UnansweredUpdate>();
  const lastWrite = writer.lastWrite;
  const candidate = useMemo(
    () => matchingUpdate(unanswered, reading.state, lastWrite),
    [unanswered, reading.state, lastWrite],
  );
  const chainRead = useVersionList(bridge, candidate?.workflowVersionId);
  const chain = chainRead.state;
  const latest = chain.kind === "loaded" ? chain.value.versions.at(-1) : undefined;
  useEffect(() => {
    if (
      !unanswered ||
      !candidate ||
      saving ||
      !saved ||
      saved.versionNumber !== unanswered.request.expectedVersionNumber ||
      latest?.workflowVersionId !== candidate.workflowVersionId ||
      latest.savedBy.kind !== "user"
    )
      return;
    setUnanswered(undefined);
    setSaved(candidate);
    report(undefined);
    if (unanswered.edit === edit) {
      writer.saved(unanswered.request.builderSave === "retryPackages" ? lastWrite : undefined);
      setDraftFailure(undefined);
      setSaveIssues([]);
      const next = withLayout(localDraft(candidate.document, candidate), start.kinds);
      setHistory((previous) => ({
        ...previous,
        current: next,
        ...(unanswered.request.restoredVersionNumber !== undefined && {
          past: [...previous.past, previous.current].slice(-HISTORY_LIMIT),
          future: [],
        }),
      }));
    } else {
      // An edit made while the save was settling may still need the new version.
      writer.rebase(draftRequest(candidate, current));
    }
    // The version is durable. A missing reply cannot authorize launching or leaving now.
    announceSave(announce, candidate, `Version ${candidate.versionNumber} is saved`);
    location.refresh();
  }, [
    unanswered,
    candidate,
    saving,
    saved,
    latest,
    lastWrite,
    writer,
    edit,
    current,
    start.kinds,
    announce,
    location,
    report,
  ]);
  const status = useLatestRef({
    edit,
    saving,
    unsaved,
    draftFailure,
    saved,
    revision: { ...current, document: draft },
  });
  // An explicit retry must send the current revision again after a failed automatic write.
  const keepDraft = useCallback(() => {
    const { saved, revision, draftFailure } = status.current;
    if (draftFailure !== undefined) writer.schedule(draftRequest(saved, revision), true);
    return writer.flush(true);
  }, [status, writer]);
  useEffect(() => {
    if (start.keepDraft && start.saved !== undefined) {
      writer.schedule(draftRequest(start.saved, initial), false);
    }
  }, [initial, start.keepDraft, start.saved, writer]);
  useEffect(() => {
    const unregister = pendingSaves.register(
      async () => {
        if (!(await writer.flush())) throw new Error("The workflow draft could not be saved.");
      },
      () => writer.isSaved,
      owner,
    );
    return () => {
      unregister();
      if (!writer.isSaved) void pendingSaves.setting(writer.flush(), Boolean, owner);
    };
  }, [writer, owner]);
  useEffect(
    () =>
      frameStore.leaveGuard.register({
        edit: () => status.current.edit,
        isStayingOn: (next) =>
          (!status.current.saving && status.current.unsaved === undefined && writer.isSaved) ||
          (next.kind === "workflows" &&
            next.tab === "builder" &&
            (next.definitionId === definitionId ||
              (promoted.current !== undefined && next.definitionId === promoted.current))),
        ask: () => {
          if (status.current.saving) return Promise.resolve(false);
          // A layout-only change needs a durable write but no version decision.
          if (status.current.unsaved === undefined && status.current.draftFailure === undefined) {
            return writer
              .flush()
              .then(
                (kept) => kept && !status.current.saving && status.current.unsaved === undefined,
              );
          }
          return new Promise<LeaveDecision>((resolve) => {
            setLeave(
              (): ResolveLeave => (choice, promote) => {
                if (choice !== "draft") {
                  setLeave(undefined);
                  resolve(choice === "saved" ? (promote ?? true) : false);
                  return;
                }
                setSaving(true);
                void keepDraft().then((kept) => {
                  setSaving(false);
                  if (!kept) return;
                  setLeave(undefined);
                  resolve(true);
                });
              },
            );
          });
        },
      }),
    [definitionId, frameStore, status, writer, keepDraft],
  );
  function select(ids: readonly string[]): void {
    setSelection({ nodes: new Set(ids), edges: new Set() });
    setInspectorOpen(ids.length === 1);
  }
  function apply(next: History, announcement?: string): void {
    if (!hasServiceAnswered || saving) return;
    setHistory(next);
    const doc = next.current.document;
    showConnectionRefusal(undefined);
    if (
      saveIssues.length > 0 &&
      (doc.name !== document.name ||
        doc.trigger !== document.trigger ||
        doc.nodes !== document.nodes ||
        doc.edges !== document.edges)
    )
      setSaveIssues([]);
    if (unfinished.size > 0) {
      const remaining = workflowNodes(doc);
      setUnfinished((fields) => {
        const kept = new Map(fields);
        for (const path of fields.keys())
          if (!remaining.some(({ id }) => path.startsWith(`${id}/`))) kept.delete(path);
        return kept.size === fields.size ? fields : kept;
      });
    }
    if (selection.nodes.size + selection.edges.size > 0) {
      const nodes = new Set<string>();
      for (const { id } of workflowNodes(doc)) if (selection.nodes.has(id)) nodes.add(id);
      for (const { id } of doc.layout?.notes ?? []) if (selection.nodes.has(id)) nodes.add(id);
      const edges = new Set<string>();
      for (const { id } of doc.edges) if (selection.edges.has(id)) edges.add(id);
      if (nodes.size !== selection.nodes.size || edges.size !== selection.edges.size)
        setSelection({ nodes, edges });
    }
    writer.schedule(draftRequest(saved, next.current), doc.layout !== document.layout);
    if (announcement !== undefined) announce(announcement);
  }
  function commit(revision: Revision, announcement?: string): void {
    const grouped = revision.group !== undefined && revision.group === current.group;
    apply(
      {
        past: grouped ? past : [...past, current].slice(-HISTORY_LIMIT),
        current: revision,
        future: [],
      },
      announcement,
    );
  }
  function change(next: WorkflowDraftDocument, announcement?: string, group?: string): void {
    if (next === document) return;
    const bound = bindReferences(next, { document, fields: current.fields });
    const revision = { ...current, ...bound, document: localDraft(bound.document, saved) };
    if (group === "viewport") {
      apply({ ...history, current: revision });
      return;
    }
    commit({ ...revision, group }, announcement);
  }
  async function pin(nodeId: WorkflowNodeId, items: WorkflowPinnedItem[] | null): Promise<boolean> {
    if (!hasServiceAnswered || saving) return false;
    const announcement = items === null ? "Unpinned output" : "Pinned output";
    if (saved === undefined || !canPinNode(saved.document, nodeId, start.kinds)) {
      change(withPin(document, nodeId, items), announcement);
      return true;
    }
    // Drain edits before the same write updates the saved pin and drops its draft override.
    setSaving(true);
    try {
      await writer.flush();
      const reply = canContinue()
        ? await callDaemon(bridge, "workflow.pinData.update", {
            definitionId: saved.id,
            nodeId,
            items,
          })
        : interruptedWrite();
      if (reply.status === "refused") {
        report(refusedActWords("save test data", reply.refusal));
        return false;
      }
      if (reply.value.draftUpdatedAt !== undefined)
        writer.pinCleared(nodeId, reply.value.draftUpdatedAt);
      function clearOverride(revision: Revision): Revision {
        if (revision.document.pinData?.[nodeId] === undefined) return revision;
        return { ...revision, document: withPin(revision.document, nodeId, null) };
      }
      setHistory(({ past, current, future }) => ({
        past: past.map(clearOverride),
        current: clearOverride(current),
        future: future.map(clearOverride),
      }));
      setSaved((latest) =>
        latest === undefined
          ? latest
          : {
              ...latest,
              document: withPin(latest.document, nodeId, items),
            },
      );
      report(undefined);
      announce(announcement);
      return true;
    } finally {
      setSaving(false);
    }
  }
  const providerFailure = useDraftProviderFailure();
  const complete =
    hasServiceAnswered && !(hasAgent && providerFailure) && !saving && unfinished.size === 0;
  const canSave = complete && unsaved !== undefined;
  const canRestore = (version: WorkflowVersionReadResponse) =>
    complete &&
    saved?.id === version.definitionId &&
    !(providerFailure && usesAgent(version.document));
  const canRetryPackages =
    complete &&
    unsaved === undefined &&
    draftFailure === undefined &&
    saved !== undefined &&
    saved.packageWarnings.length > 0;
  async function saveVersion(then?: (version: SavedVersion) => void): Promise<void> {
    if (!canSave && !canRetryPackages) return;
    if (hasAgent && agents === undefined) {
      report("Load the sidekick list before saving this workflow.");
      return;
    }
    if (document.trigger === undefined || issues.length > 0) {
      report("Resolve the issues below before saving.");
      return;
    }
    await publish({ ...localDraft(document, saved), trigger: document.trigger }, then);
  }
  async function publish(
    ready: WorkflowVersionReadResponse["document"],
    then?: (version: SavedVersion) => void,
    restored?: number,
  ): Promise<string | undefined> {
    const retry = restored === undefined && canRetryPackages;
    const source = restored ?? current.restoredVersion;
    setSaving(true);
    if (restored === undefined) {
      setSaveIssues([]);
      report(undefined);
    }
    try {
      const { pinData: _savedPins, ...body } = ready;
      const restoredBody = restored === undefined ? undefined : withLayout(body, start.kinds);
      // Even a draft conflict may mean that the original update was committed.
      if (unanswered) {
        reading.retry();
        if (chain.kind === "failed" && chain.retryStanding === "spent") chainRead.retry();
        // Even a different Restore can start from an unchanged draft. A guarded
        // replacement proves the old save cannot still commit before we retry.
        if (writer.isSaved && writer.lastWrite === unanswered.request.expectedDraft)
          writer.schedule(draftRequest(saved, status.current.revision), false);
      }
      if (!(await keepDraft())) {
        // The writer already reports a failed save beside Save and Leave.
        return restored === undefined
          ? undefined
          : "Couldn’t restore this version · Couldn’t keep the draft";
      }
      if (!canContinue()) throw new RefusalError(interruptedWrite().refusal);
      const held = writer.lastWrite;
      let result: WorkflowDefinitionCreateResponse;
      if (saved === undefined) {
        result = unwrapDaemonReply(
          await callDaemon(bridge, "workflow.definition.create", {
            document: ready,
            origin: { kind: "newWorkflowDraft" },
            ...(held && held.definitionId === undefined && { expectedDraft: held }),
          }),
        );
      } else {
        const request: WorkflowDefinitionUpdateRequest = {
          definitionId: saved.id,
          expectedVersionNumber: saved.versionNumber,
          builderSave: retry ? "retryPackages" : "draft",
          ...(held?.definitionId !== undefined && { expectedDraft: held }),
          document: ready,
          ...(retry || source === undefined ? {} : { restoredVersionNumber: source }),
        };
        const reply = await callDaemon(bridge, "workflow.definition.update", request);
        if (answerLost(reply)) {
          writer.checkSave();
          setUnanswered({ request, edit, before: reading.state });
          reading.retry();
        }
        const { pinData, ...version } = unwrapDaemonReply(reply);
        result = version;
        setSaved((latest) => {
          if (latest === undefined) return latest;
          const { tags } = latest.document;
          // The inspector follows the saved webhook independently of the draft.
          const {
            webhookTokenCreatedAt: _created,
            webhookTokenLastUsedAt: _used,
            webhookLastFire: _fire,
            ...withoutWebhook
          } = latest;
          return {
            ...withoutWebhook,
            ...version,
            name: ready.name,
            document: { ...ready, pinData, ...(tags === undefined ? {} : { tags }) },
          };
        });
      }
      setUnanswered(undefined);
      writer.saved(retry ? held : undefined);
      setDraftFailure(undefined);
      report(undefined);
      if (restoredBody === undefined)
        setHistory({ ...history, current: { document: body, fields: current.fields } });
      else {
        setSaveIssues([]);
        showConnectionRefusal(undefined);
        select([]);
        setHistory({
          past: [...past, current].slice(-HISTORY_LIMIT),
          current: restoredBody,
          future: [],
        });
      }
      location.refresh();
      announceSave(
        announce,
        result,
        restored === undefined
          ? `Saved version ${result.versionNumber}`
          : `Restored version ${restored} as version ${result.versionNumber}`,
      );
      const promote =
        saved === undefined
          ? (): void => {
              promoted.current = result.definitionId;
              frameStore.replaceRoute({
                kind: "workflows",
                tab: "builder",
                definitionId: result.definitionId,
              });
            }
          : undefined;
      if (leave) leave("saved", promote);
      else promote?.();
      if (canContinue()) then?.(result);
      return undefined;
    } catch (error: unknown) {
      const refused = coerceToRefusal(error, "workflow-save");
      if (restored !== undefined) return refusedActWords("restore this version", refused);
      if (refused.workflowFindings?.length)
        setSaveIssues(refused.workflowFindings.map(findingIssue));
      report(refusedActWords("save this workflow", refused));
      return undefined;
    } finally {
      setSaving(false);
    }
  }
  const previous = past.at(-1);
  const later = future.at(-1);
  return {
    document,
    saved,
    registry,
    callbackTools,
    toolInventory,
    agents,
    selection,
    selected,
    inspectorOpen: inspectorOpen && selected !== undefined,
    setInspectorOpen,
    isSelectionToolOnly,
    graph,
    fields: current.fields,
    fieldSample:
      inspectorOpen && selected?.id === fieldSample?.step.nodeId ? fieldSample : undefined,
    setFieldSample,
    issues: saveIssues.length === 0 ? issues : [...issues, ...saveIssues],
    connectionRefusal,
    showConnectionRefusal,
    draftFailure,
    failure: failure ?? (missingAgent ? MISSING_AGENT : undefined),
    unsaved,
    saving,
    canSave,
    canRestore,
    canRetryPackages,
    leave,
    select,
    updateSelection: (part, changes) => {
      if (changes.length === 0) return;
      setSelection((current) => {
        const ids = new Set(current[part]);
        for (const change of changes) {
          if (change.selected) ids.add(change.id);
          else ids.delete(change.id);
        }
        return { ...current, [part]: ids };
      });
      setInspectorOpen(true);
    },
    deleteSelection: () => {
      if (saving || selection.nodes.size + selection.edges.size === 0) return;
      change(removeSelection(document, selection.nodes, selection.edges), "Removed selection");
      select([]);
    },
    disconnect: (edgeId) => {
      change(removeSelection(document, new Set(), new Set([edgeId])), "Removed connection");
    },
    change,
    unfinished,
    flush: () => writer.flush(),
    holdInput: (key, value, expected) => {
      setUnfinished((current) => {
        if (current.get(key) === value || (expected !== undefined && current.get(key) !== expected))
          return current;
        const next = new Map(current);
        if (value === undefined) next.delete(key);
        else next.set(key, value);
        return next;
      });
    },
    discardInputs: () => {
      setUnfinished(new Map());
    },
    report,
    tagsChanged: (tags) => {
      setSaved((latest) =>
        latest === undefined ? latest : { ...latest, document: { ...latest.document, tags } },
      );
    },
    pin,
    setting: (patch) => {
      setSaved((latest) =>
        latest === undefined ? latest : ({ ...latest, ...patch } as WorkflowDefinitionReadResponse),
      );
    },
    undo:
      previous === undefined
        ? undefined
        : () => {
            apply(
              { past: past.slice(0, -1), current: previous, future: [...future, current] },
              "Undid change",
            );
          },
    redo:
      later === undefined
        ? undefined
        : () => {
            apply(
              { past: [...past, current], current: later, future: future.slice(0, -1) },
              "Redid change",
            );
          },
    save: (then) => {
      void saveVersion(then);
    },
    restore: async (version) => {
      if (!canRestore(version)) return "This workflow isn’t ready to restore.";
      // Pins and tags belong to the live definition, outside the selected version’s body.
      const { pinData: _pins, tags: _tags, ...body } = version.document;
      return publish(body, undefined, version.versionNumber);
    },
  };
}

// The first save replaces the editor. Report the version and its warning together before leaving.
function announceSave(announce: Announce, version: SavedVersion, words: string): void {
  if (version.packageWarnings.length > 0) {
    announce(`${words} · ${PACKAGES_NOT_LOCKED}`, "assertive");
  } else {
    announce(words);
  }
}

function draftRequest(
  saved: WorkflowDefinitionReadResponse | undefined,
  { document, restoredVersion }: Revision,
): WorkflowDraftUpdateRequest {
  if (saved === undefined) return { document };
  return {
    definitionId: saved.id,
    basedOnVersionNumber: saved.versionNumber,
    ...(restoredVersion === undefined ? {} : { restoredVersionNumber: restoredVersion }),
    document,
  };
}

// History and draft writes hold only local pins. A layout edit must never save a snapshot of
// definition pins that a run page may since have changed or removed.
function localDraft(
  document: WorkflowDraftDocument,
  saved: WorkflowDefinitionReadResponse | undefined,
): WorkflowDraftDocument {
  if (saved === undefined) return document;
  const { pinData, tags: _tags, ...body } = document;
  if (pinData === undefined) return body;
  const edits = Object.entries(pinData).filter(
    ([id, items]) => saved.document.pinData?.[id] !== items,
  );
  return edits.length === 0 ? body : { ...body, pinData: Object.fromEntries(edits) };
}

function withPin<T extends WorkflowDraftDocument>(
  document: T,
  nodeId: WorkflowNodeId,
  items: WorkflowPinnedItem[] | null,
): T {
  const pinData = { ...document.pinData };
  if (items === null) delete pinData[nodeId];
  else pinData[nodeId] = items;
  return { ...document, pinData };
}
