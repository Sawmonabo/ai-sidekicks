import { useLayoutEffect, useRef, useState } from "react";

import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type {
  WorkflowStepTab,
  WorkflowStepTabArtifactCreateRequest,
  WorkflowStepTabArtifactCreateResponse,
} from "@ai-sidekicks/contracts/workflow/run/step/methods";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { stepTabKey } from "../step/address.js";

/** The tabs kept while a run is open. Only the selected artifact reads a page of bytes. */
export interface RunArtifacts {
  readonly tabs: readonly ArtifactTab[];
  readonly selected: string;
  readonly select: (key: string) => void;
  readonly open: (step: WorkflowStep, which: WorkflowStepTab, label: string) => void;
  readonly retry: (tab: ArtifactTab) => void;
  readonly close: () => void;
  readonly selectedTabRef: React.RefObject<HTMLElement | null>;
  readonly tabsRef: React.RefObject<HTMLDivElement | null>;
}

/** The graph and its step panel share a tab so returning keeps the person's selection. */
export const GRAPH_TAB = "graph";

/** Open a snapshot of a step tab. Changing steps or closing the tab cannot redirect a late reply. */
export function useRunArtifacts(bridge: PlatformBridge): RunArtifacts {
  const [tabs, setTabs] = useState<readonly ArtifactTab[]>([]);
  const [selected, select] = useState(GRAPH_TAB);
  const selectedTabRef = useRef<HTMLElement>(null);
  const tabsRef = useRef<HTMLDivElement>(null);
  const focusAfterChange = useRef(false);
  useLayoutEffect(() => {
    if (focusAfterChange.current) {
      focusAfterChange.current = false;
      (selectedTabRef.current ?? tabsRef.current)?.focus();
    }
  }, [selected]);

  function publish(tab: ArtifactTab): void {
    void callDaemon(bridge, "workflow.step.tabArtifact.create", tab.request).then((reply) => {
      setTabs((current) => current.map((item) => (item === tab ? { ...tab, reply } : item)));
    });
  }
  return {
    tabs,
    selected,
    select,
    tabsRef,
    selectedTabRef,
    open(step, which, label) {
      const { workflowRunId, nodeId, executionIndex, attempt } = step;
      const key = stepTabKey(step, which);
      if (!tabs.some((tab) => tab.key === key)) {
        const tab: ArtifactTab = {
          key,
          label,
          request: { workflowRunId, nodeId, executionIndex, attempt, which },
        };
        setTabs((current) => [...current, tab]);
        publish(tab);
      }
      focusAfterChange.current = true;
      select(key);
    },
    retry(tab) {
      const pending = { key: tab.key, label: tab.label, request: tab.request };
      setTabs((current) => current.map((item) => (item === tab ? pending : item)));
      publish(pending);
    },
    close() {
      setTabs((current) => current.filter((item) => item.key !== selected));
      focusAfterChange.current = true;
      select(GRAPH_TAB);
    },
  };
}

interface ArtifactTab {
  readonly key: string;
  readonly label: string;
  readonly request: WorkflowStepTabArtifactCreateRequest;
  readonly reply?: DaemonReply<WorkflowStepTabArtifactCreateResponse>;
}
