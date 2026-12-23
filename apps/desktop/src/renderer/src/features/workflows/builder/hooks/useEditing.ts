import { clearMissingAgents } from "../agents.js";
import { kindOf } from "../../canvas/kinds.js";
import { agentDefinitionFeedFor } from "#renderer/services/daemon/definitions.js";
import {
  useCallbackTools,
  type CallbackToolReading,
} from "#renderer/services/daemon/hooks/useCallbackTools.js";
import {
  useAgentDefinitions,
  type AgentDefinitionReading,
} from "#renderer/store/agents/hooks/useAgentDefinitions.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useEffect, useMemo, useRef, useState } from "react";
import type {
  WorkflowDraftDocument,
  WorkflowNodeId,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowGraphCheckInput } from "@ai-sidekicks/contracts/workflow/definition/refusals";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { BuilderLocation, EditorStart } from "../author.js";
import {
  blankWorkflow,
  dirtyNodes,
  findingWords,
  graphInput,
  isToolOnly,
  unsavedWords,
  validationIssues,
  workflowNodes,
} from "../document.js";
import { WorkflowDraftWriter } from "../drafts.js";

/** Document, selection and typed edits shared by the canvas, toolbar and inspector. */
export interface WorkflowEditing {
  readonly document: WorkflowDraftDocument;
  readonly registry: AgentDefinitionReading;
  readonly callbackTools: CallbackToolReading;
  readonly agentNames: ReadonlyMap<string, string> | undefined;
  readonly saved: WorkflowDefinitionReadResponse | undefined;
  readonly selected: WorkflowTriggerNode | undefined;
  readonly isSelectionToolOnly: boolean;
  readonly graph: WorkflowGraphCheckInput;
  readonly issues: readonly string[];
  readonly dirty: WorkflowNodeId[];
  readonly failure: string | undefined;
  readonly unsaved: string | undefined;
  readonly saving: boolean;
  readonly unfinished: ReadonlyMap<string, string>;
  readonly holdInput: (key: string, value: string | undefined) => void;
  readonly discardInputs: () => void;
  readonly flush: () => Promise<boolean>;
  readonly leave: ((allow: boolean) => void) | undefined;
  readonly select: (nodeId: string | undefined) => void;
  readonly change: (
    document: WorkflowDraftDocument,
    announcement?: string,
    coalesce?: string,
  ) => void;
  readonly metadata: (
    patch: Pick<WorkflowDraftDocument, "tags" | "pinData">,
    announcement?: string,
  ) => void;
  readonly setting: (patch: Partial<WorkflowDefinitionReadResponse>) => void;
  readonly report: (detail: string | undefined) => void;
  readonly undo: (() => void) | undefined;
  readonly redo: (() => void) | undefined;
  readonly save: (then?: () => void) => void;
  readonly restore: (document: WorkflowDraftDocument, version: number) => void;
  readonly started: () => void;
}

interface Revision {
  readonly document: WorkflowDraftDocument;
  readonly restoredVersion?: number | undefined;
  readonly group?: string | undefined;
}
interface History {
  readonly past: Revision[];
  readonly current: Revision;
  readonly future: Revision[];
}

const HISTORY_LIMIT = 200;

/** Keep local editing atomic and serialize draft writes ahead of a version commit. */
export function useEditing(start: EditorStart, location: BuilderLocation): WorkflowEditing {
  const {
    sources: { bridge, clock },
    frameStore,
    definitionId,
  } = location;
  const announce = useAnnounce();
  const [history, setHistory] = useState<History>({
    past: [],
    current: { document: start.document, restoredVersion: start.restoredVersion },
    future: [],
  });
  const { past, current, future } = history;
  const hasAgent = current.document.nodes.some(
    (node) => kindOf(start.kinds, node)?.category === "agent",
  );
  const registry = useAgentDefinitions(agentDefinitionFeedFor(bridge), hasAgent);
  const callbackTools = useCallbackTools(
    bridge,
    clock,
    current.document.nodes.some((node) =>
      kindOf(start.kinds, node)?.params.some((field) => field.type === "callbackTool"),
    ),
  );
  const catalog = callbackTools.state.kind === "loaded" ? callbackTools.state.value : undefined;
  const agentNames = useMemo(
    () =>
      registry.state.status === "served"
        ? new Map<string, string>(
            registry.state.definitions
              .filter((row) => !row.orphaned)
              .map((row) => [row.definitionId, row.name]),
          )
        : undefined,
    [registry.state],
  );
  const document = useMemo(
    () =>
      agentNames === undefined
        ? current.document
        : clearMissingAgents(current.document, start.kinds, agentNames),
    [current.document, start.kinds, agentNames],
  );
  const missingAgent = current.document !== document;
  const [selectedId, select] = useState<string>();
  const [saved, setSaved] = useState(start.saved);
  const [lastRunDocument, setLastRunDocument] = useState(start.saved?.document ?? blankWorkflow);
  const [saving, setSaving] = useState(false);
  const [failure, report] = useState<string>();
  const [leave, setLeave] = useState<(allow: boolean) => void>();
  const [unfinished, setUnfinished] = useState<ReadonlyMap<string, string>>(new Map());
  const [draftFailure, setDraftFailure] = useState<string>();
  const writer = useMemo(
    () => new WorkflowDraftWriter(bridge, clock, setDraftFailure),
    [bridge, clock],
  );
  const promoted = useRef<string | undefined>(undefined);
  const graph = useMemo(() => graphInput(document, start.kinds), [document, start.kinds]);
  const selected = workflowNodes(document).find((node) => node.id === selectedId);
  const isSelectionToolOnly = useMemo(
    () => selected !== undefined && isToolOnly(graph, selected.id),
    [graph, selected],
  );
  const issues = useMemo(
    () => validationIssues(graph, document, start.kinds, catalog),
    [graph, document, start.kinds, catalog],
  );
  const dirty = useMemo(() => dirtyNodes(lastRunDocument, document), [lastRunDocument, document]);
  const changes = useMemo(
    () => unsavedWords(document, saved?.document ?? blankWorkflow(), saved?.versionNumber),
    [document, saved],
  );
  const unsaved = unfinished.size > 0 ? "Finish editing JSON before saving." : changes;
  const status = useLatestRef({ saving, unsaved, draftFailure, saved, document });
  useEffect(() => {
    if (start.keepDraft && start.saved !== undefined) {
      writer.schedule(
        {
          definitionId: start.saved.id,
          basedOnVersionNumber: start.saved.versionNumber,
          document: start.document,
        },
        false,
      );
    }
  }, [start, writer]);
  useEffect(
    () => () => {
      void writer.flush();
    },
    [writer],
  );
  useEffect(
    () =>
      frameStore.leaveGuard.register({
        isStayingOn: (next) =>
          (!status.current.saving &&
            status.current.unsaved === undefined &&
            status.current.draftFailure === undefined) ||
          (next.kind === "workflows" &&
            next.tab === "builder" &&
            (next.definitionId === definitionId ||
              (promoted.current !== undefined && next.definitionId === promoted.current))),
        ask: () => {
          if (status.current.saving) return Promise.resolve(false);
          return new Promise<boolean>((resolve) => {
            setLeave(() => (allow: boolean) => {
              if (!allow || promoted.current !== undefined) {
                setLeave(undefined);
                resolve(allow);
                return;
              }
              const { saved, document, draftFailure } = status.current;
              if (draftFailure !== undefined) {
                writer.schedule(
                  saved === undefined
                    ? { document }
                    : {
                        definitionId: saved.id,
                        basedOnVersionNumber: saved.versionNumber,
                        document,
                      },
                  true,
                );
              }
              void writer.flush().then((kept) => {
                setLeave(undefined);
                resolve(kept);
              });
            });
          });
        },
      }),
    [definitionId, frameStore, status, writer],
  );
  function apply(next: History, announcement?: string): void {
    if (saving) return;
    setHistory(next);
    const doc = next.current.document;
    writer.schedule(
      saved === undefined
        ? { document: doc }
        : { definitionId: saved.id, basedOnVersionNumber: saved.versionNumber, document: doc },
      doc.layout !== document.layout,
    );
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
    if (group === "viewport") {
      apply({ ...history, current: { ...current, document: next } });
      return;
    }
    commit({ document: next, group }, announcement);
  }
  async function saveVersion(then?: () => void): Promise<void> {
    if (saving || unsaved === undefined || unfinished.size > 0) return;
    if (hasAgent && agentNames === undefined) {
      report("Load the sidekick list before saving this workflow.");
      return;
    }
    if (document.trigger === undefined || issues.length > 0) {
      report("Resolve the issues below before saving.");
      return;
    }
    const ready = { ...document, trigger: document.trigger };
    setSaving(true);
    try {
      await writer.flush();
      const result =
        saved === undefined
          ? unwrapDaemonReply(
              await callDaemon(bridge, "workflow.definition.create", {
                document: ready,
                origin: { kind: "newWorkflowDraft" },
              }),
            )
          : unwrapDaemonReply(
              await callDaemon(bridge, "workflow.definition.update", {
                definitionId: saved.id,
                expectedVersionNumber: saved.versionNumber,
                document: ready,
                ...(current.restoredVersion === undefined
                  ? {}
                  : { restoredVersionNumber: current.restoredVersion }),
              }),
            );
      const next: WorkflowDefinitionReadResponse = {
        ...(saved ?? { permissionLevel: "yolo", backgroundBrowser: "settingsDefault" }),
        ...result,
        id: result.definitionId,
        name: ready.name,
        document: ready,
      };
      writer.saved();
      setDraftFailure(undefined);
      setSaved(next);
      report(undefined);
      setHistory({ ...history, current: { document: ready } });
      location.refresh();
      announce(`Saved version ${result.versionNumber}`);
      if (saved === undefined) {
        promoted.current = result.definitionId;
        frameStore.replaceRoute({
          kind: "workflows",
          tab: "builder",
          definitionId: result.definitionId,
        });
      }
      then?.();
    } catch (error: unknown) {
      const refused = coerceToRefusal(error, "workflow-save");
      report(
        refused.workflowFindings?.map((finding) => findingWords(finding, document)).join(" · ") ??
          refusedActWords("save this workflow", refused),
      );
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
    agentNames,
    selected,
    isSelectionToolOnly,
    graph,
    issues,
    dirty,
    failure:
      draftFailure ??
      failure ??
      (missingAgent
        ? "A sidekick was removed. Review the affected steps before saving."
        : undefined),
    unsaved,
    saving,
    leave,
    select,
    change,
    unfinished,
    flush: () => writer.flush(),
    holdInput: (key, value) => {
      setUnfinished((current) => {
        if (current.get(key) === value) return current;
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
    metadata: (patch, announcement) => {
      const revise = (revision: Revision): Revision => ({
        ...revision,
        document: { ...revision.document, ...patch },
      });
      apply(
        { past: past.map(revise), current: revise(current), future: future.map(revise) },
        announcement,
      );
      if (saved !== undefined) setSaved({ ...saved, document: { ...saved.document, ...patch } });
    },
    setting: (patch) => {
      if (saved !== undefined) setSaved({ ...saved, ...patch } as WorkflowDefinitionReadResponse);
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
    restore: (doc, version) => {
      commit({ document: doc, restoredVersion: version }, `Loaded version ${version}`);
    },
    started: () => {
      setLastRunDocument(document);
    },
  };
}
